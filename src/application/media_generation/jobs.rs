use super::*;
use crate::{
  application::{app::App, session::SessionSlot},
  executor::ExecutionControl,
  extension_host::media::video::VideoMode,
};
use std::{future::Future, sync::Mutex};
use tokio::sync::{OwnedMutexGuard, OwnedRwLockReadGuard};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub(in crate::application) struct Caller<'a> {
  pub app: &'a Arc<App>,
  pub control: &'a ExecutionControl,
  pub submission: &'a Submission,
  pub owner: Arc<SessionSlot>,
  pub leases: (OwnedRwLockReadGuard<()>, OwnedRwLockReadGuard<()>),
}

/// The decision to begin is shared with the foreground. Cancellation wins until the writer
/// claims the send, and cannot drop that writer once it has done so.
#[derive(Default)]
pub(in crate::application) struct Submission(Arc<Mutex<Start>>);
#[derive(Default)]
enum Start {
  #[default]
  Pending,
  Cancelled,
  Started,
}
impl Start {
  fn claim(&mut self, control: &ExecutionControl) -> bool {
    if control.is_cancelled() || !matches!(self, Self::Pending) {
      return false;
    }
    *self = Self::Started;
    true
  }
}
impl Submission {
  /// Returns whether the one paid send has been claimed.
  pub(in crate::application) fn cancel(&self) -> bool {
    let mut start = self.0.lock().unwrap();
    if matches!(*start, Start::Started) {
      return true;
    }
    *start = Start::Cancelled;
    false
  }
}
impl Drop for Submission {
  fn drop(&mut self) {
    self.cancel();
  }
}

const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
struct SubmissionDeadline {
  stop: CancellationToken,
  deadline: Instant,
  draining: bool,
}
impl SubmissionDeadline {
  async fn network<F: Future>(&mut self, future: F) -> Result<F::Output, String> {
    tokio::pin!(future);
    if !self.draining {
      tokio::select! {
        biased;
        _ = self.stop.cancelled() => {
          self.deadline = self.deadline.min(Instant::now() + SHUTDOWN_GRACE);
          self.draining = true;
        }
        result = tokio::time::timeout_at(self.deadline, &mut future) => {
          return result.map_err(|_| "media submission deadline exceeded; outcome unknown".into());
        }
      }
    }
    tokio::time::timeout_at(self.deadline, future)
      .await
      .map_err(|_| "media submission response not received before shutdown; outcome unknown".into())
  }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
  Submitting,
  Running,
  Downloading,
  Succeeded,
  Failed,
  OutcomeUnknown,
}
#[derive(Clone, Serialize, Deserialize)]
struct Job {
  id: String,
  kind: MediaKind,
  #[serde(default)]
  mode: VideoMode,
  provider: String,
  service: MediaProvider,
  phase: Phase,
  task_id: Option<String>,
  asset_url: Option<String>,
  #[serde(default)]
  subtitle_url: Option<String>,
  #[serde(default)]
  artifact_mime: Option<String>,
  artifacts: Vec<blobs::Blob>,
  #[serde(default)]
  timestamps: Option<blobs::Blob>,
  created_at: u64,
  updated_at: u64,
  error: Option<String>,
  #[serde(default)]
  next_poll_at: u64,
}
impl Job {
  fn view(&self) -> Value {
    let failure = match self.phase {
      Phase::OutcomeUnknown => Some((
        "operation.outcome_unknown",
        "Generation may have taken effect. Reconcile this job; do not resubmit",
      )),
      Phase::Failed => {
        Some(("media.generation_failed", "Upstream generation failed or was cancelled"))
      }
      Phase::Downloading if self.error.is_some() => Some((
        "media.download_failed",
        "Download failed. Check job status to retry the download without regenerating",
      )),
      _ => None,
    };
    let (error_code, error) = failure.unzip();
    let error_details = (self.phase == Phase::OutcomeUnknown).then(|| json!({"kind":"unknown"}));
    json!({"job_id":self.id,"kind":self.kind,"mode":self.mode,"provider":self.provider,"model":self.service.model,"status":self.phase,"artifacts":self.artifacts,"timestamps":self.timestamps,"created_at":self.created_at,"updated_at":self.updated_at,"error":error,"error_code":error_code,"error_details":error_details,"next_action":if matches!(self.phase,Phase::Running|Phase::Downloading) { Some("status") } else { None },"poll_after_seconds":if self.phase==Phase::Running {Some(5)} else {None}})
  }
}
pub use crate::extensions::media_runtime::MediaRequest as Request;
/// Host-enforced extension scope. Empty presets is reserved for user-facing job recovery.
pub struct Scope {
  pub video: bool,
  pub presets: &'static [&'static str],
}
impl Scope {
  fn accepts(&self, preset: &str) -> bool {
    self.presets.is_empty() || self.presets.contains(&preset)
  }
}
impl MediaHub {
  pub async fn recover(
    &self,
    job_id: String,
    directory: &Path,
    accounts: &AccountRegistry,
    video: bool,
  ) -> Result<Value, String> {
    let request =
      Request { action: Some("status".into()), job_id: Some(job_id), ..Default::default() };
    self.execute_scoped(request, "", directory, accounts, Scope { video, presets: &[] }, None).await
  }
  pub(in crate::application) async fn execute_scoped(
    &self,
    request: Request,
    call_id: &str,
    directory: &Path,
    accounts: &AccountRegistry,
    scope: Scope,
    caller: Option<Caller<'_>>,
  ) -> Result<Value, String> {
    if let Some(model) = &request.model {
      crate::extensions::catalog::validate_model(model)?;
    }
    let video = scope.video;
    let action = request.action.as_deref().unwrap_or("run");
    if action != "run" && request.model.is_some() {
      return Err("model is only accepted when submitting a new job; existing jobs retain their original model".into());
    }
    if action == "run" && (scope.presets.is_empty() || caller.is_none()) {
      return Err("generation requires an extension service scope".into());
    }
    if !matches!(action, "run" | "status" | "list_jobs") {
      return Err("invalid media action".into());
    }
    if action == "run" && request.job_id.is_some() {
      return Err("run does not accept job_id; use status to resume a job".into());
    }
    let jobs = directory.join(".media-jobs");
    if action == "list_jobs" {
      let mut rows = Vec::new();
      let mut unreadable_jobs = Vec::new();
      match tokio::fs::read_dir(&jobs).await {
        Ok(mut entries) => {
          while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
            if entry.path().extension().is_some_and(|s| s == "json") {
              let job: Job = match read_job(&entry.path()).await {
                Ok(job) => job,
                Err(_) => {
                  unreadable_jobs.push(entry.file_name().to_string_lossy().into_owned());
                  continue;
                }
              };
              if (job.kind == MediaKind::Video) == video && scope.accepts(&job.service.preset) {
                rows.push(job.view());
              }
            }
          }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
      }
      rows.sort_by_key(|v| std::cmp::Reverse(v["created_at"].as_u64().unwrap_or_default()));
      return Ok(json!({"jobs":rows,"unreadable_jobs":unreadable_jobs}));
    }
    let id = if action == "run" {
      blobs::blob_id(format!("{video}:{call_id}").as_bytes())
    } else {
      request.job_id.clone().ok_or("status requires job_id")?
    };
    if !blobs::is_blob_id(&id) {
      return Err("invalid job_id".into());
    }
    let path = jobs.join(format!("{id}.json"));
    let lock = self.locks.lock(&path).await;
    let state = self.state.read().unwrap().clone();
    if action == "status" || tokio::fs::try_exists(&path).await.map_err(|e| e.to_string())? {
      let mut job: Job = read_job(&path).await?;
      if (job.kind == MediaKind::Video) != video || !scope.accepts(&job.service.preset) {
        return Err("job belongs to a different tool".into());
      }
      self.advance(&mut job, &path, directory, accounts, &state).await?;
      return Ok(job.view());
    }
    if video && request.kind.is_some_and(|kind| kind != MediaKind::Video) {
      return Err("video_generate requires video kind".into());
    }
    let kind = if video {
      MediaKind::Video
    } else {
      request.kind.ok_or("audio generation requires kind: speech, music or sound_effect")?
    };
    if (kind == MediaKind::Video) != video || kind == MediaKind::Transcription {
      return Err("kind does not match this tool".into());
    }
    if !video
      && (!request.inputs.is_empty() || request.mode.is_some() || request.modify_mode.is_some())
    {
      return Err("video inputs/mode are not supported by audio_generate".into());
    }
    let mode = request.mode.unwrap_or_else(|| {
      use crate::extension_host::media::video::InputRole::*;
      if request.inputs.is_empty() {
        VideoMode::Text
      } else if request.inputs.iter().any(|i| i.role == SourceVideo) {
        VideoMode::Edit
      } else if request.inputs.iter().any(|i| {
        matches!(i.role, ReferenceImage | ReferenceVideo | ReferenceAudio | ReferenceVoice)
      }) {
        VideoMode::Reference
      } else if request.inputs.iter().any(|i| matches!(i.role, FirstFrame | LastFrame | Keyframe)) {
        VideoMode::Frames
      } else {
        VideoMode::Reference
      }
    });
    let sources = source_urls(directory, &request, &scope, &state.config).await?;
    let selected = request
      .provider
      .as_deref()
      .or_else(|| {
        state
          .config
          .order
          .iter()
          .find(|service_id| {
            state.config.providers.get(*service_id).is_some_and(|configured| {
              let mut effective = configured.clone();
              if let Some(model) = &request.model {
                effective.model = model.clone();
              }
              let p = &effective;
              p.enabled
                && scope.accepts(&p.preset)
                && preset(&p.preset).is_ok_and(|s| {
                  s.kind == kind
                    && super::preflight::prepare(&request, p, s.protocol, kind, mode).is_ok()
                    && p.ready_account(accounts, |c| s.protocol.credentials_ready(c))
                    && (!video
                      || (s.protocol.video_capabilities(&p.model).is_some_and(|caps| {
                        request.inputs.iter().all(|input| {
                          input.blob_id.as_ref().is_none_or(|id| {
                            caps.blob_inputs.iter().any(|kind| kind == input.role.media_type())
                              || sources.iter().any(|((svc, _), urls)| {
                                svc == *service_id
                                  && urls.get(id).is_some_and(|url| url.starts_with("https://"))
                              })
                          })
                        })
                      })))
                })
            })
          })
          .map(String::as_str)
      })
      .ok_or("no available provider supports this media kind, mode, inputs and options")?;
    let mut service = state
      .config
      .providers
      .get(selected)
      .filter(|p| p.enabled && scope.accepts(&p.preset))
      .ok_or("media provider is unknown or disabled")?
      .clone();
    if let Some(model) = &request.model {
      service.model = model.clone();
    }
    let spec = preset(&service.preset).map_err(|e| e.to_string())?;
    if spec.kind != kind {
      return Err("selected provider does not support this media kind".into());
    }
    let permit = self.permits.clone().acquire_owned().await.map_err(|e| e.to_string())?;
    let category = if video { "video" } else { "audio" };
    let service = &service;
    let sources = &sources;
    let request_ref = &request;
    let state_ref = &state;
    let (service, call, timed_audio, buffered_audio) = self
      .pools
      .route(
        ("media", &format!("{category}:{selected}"), true),
        format!("media:{category}:{}:{}", service.preset, service.model),
        service.effective_credential_ids(),
        accounts,
        |a| spec.protocol.credentials_ready(a.client.get_credentials()),
        |slot, _| async move {
          use crate::protocol::error::Error;
          let (account_id, account) =
            slot.ok_or_else(|| Error::Build("media account unavailable".into()))?;
          let credentials = account.client.get_credentials();
          let mut service = service.clone();
          service.credential_id = Some(account_id.into());
          service.credential_ids.clear();
          let request = request_ref;
          let state = state_ref;
          let (options, mut route, mut draft) =
            super::preflight::prepare(request, &service, spec.protocol, kind, mode)
              .map_err(Error::Build)?;
          let prompt = request.prompt.as_deref().unwrap_or("");
          if !spec.protocol.credentials_ready(credentials) {
            return Err(Error::Build("media account lacks required credentials".into()));
          }
          let timed_audio = spec.protocol.0.buffered_audio(&options);
          let buffered_audio =
            timed_audio || request.plan.as_ref().is_some_and(|plan| plan.buffered_audio());
          if video && !request.inputs.is_empty() {
            let inputs = super::inputs::resolve(
              &request.inputs,
              directory,
              sources.get(&(selected.into(), account_id.into())),
              &service,
              spec,
              credentials,
              state,
            )
            .await
            .map_err(|e| e.0)?;
            let protocol = spec.protocol;
            let model = service.model.clone();
            let prompt = prompt.to_owned();
            let modify_mode = request.modify_mode.clone();
            let plan = request.plan.clone();
            let defaults = service.parameters.clone();
            (route, draft) = crate::utils::blocking::cpu(move || {
              if let Some(plan) = plan {
                plan.build(&crate::extensions::media_runtime::PlanContext {
                  model: &model,
                  prompt: &prompt,
                  defaults: &defaults,
                  parameters: &options,
                  inputs: &inputs,
                })
              } else {
                protocol.video_submission(
                  &model,
                  &prompt,
                  mode,
                  &options,
                  &inputs,
                  modify_mode.as_deref(),
                )
              }
            })
            .await
            .map_err(|e| Error::Build(e.to_string()))??;
          }
          let base =
            service.base_url.as_deref().filter(|v| !v.is_empty()).unwrap_or(&spec.base_url);
          let call = spec.protocol.call(base, &route, credentials, draft)?;
          Ok((service, call, timed_audio, buffered_audio))
        },
      )
      .await
      .map_err(|e| e.to_string())?;
    let profile = if video {
      TransferProfile::VideoSubmission
    } else if timed_audio {
      TransferProfile::TimedSpeech
    } else if buffered_audio {
      TransferProfile::AudioSubmission
    } else {
      TransferProfile::Artifact
    };
    let transport = state.transport(service.proxy_enabled, profile)?;
    let now = crate::utils::time::unix_seconds();
    let job = Job {
      id,
      kind,
      mode,
      provider: selected.into(),
      service,
      phase: Phase::Submitting,
      task_id: None,
      asset_url: None,
      subtitle_url: None,
      artifact_mime: request.plan.as_ref().and_then(|plan| plan.artifact_mime()).map(str::to_owned),
      artifacts: Vec::new(),
      timestamps: None,
      created_at: now,
      updated_at: now,
      error: None,
      next_poll_at: 0,
    };
    let reservation = self.reserve_job(&jobs).await?;
    let Caller { app, control, submission, owner, leases } = caller.expect("run requires caller");
    let control = control.clone();
    let start = submission.0.clone();
    let worker = app.clone();
    let directory = directory.to_owned();
    let protocol = spec.protocol;
    let plan = request.plan;
    let stop = app.lifecycle.stop.clone();
    let paid = async move |job: &mut Job| {
      let mut deadline = SubmissionDeadline {
        stop,
        deadline: Instant::now() + Duration::from_secs(600),
        draining: false,
      };
      if video || buffered_audio {
        let reply = deadline
          .network(transport.execute(&call))
          .await?
          .map_err(|_| "media submission connection failed; outcome unknown".to_owned())?;
        if !reply.is_success() {
          return Err(format!("media submission HTTP {}; outcome unknown", reply.status));
        }
        if video {
          let value: Value = serde_json::from_slice(&reply.body)
            .map_err(|_| "invalid media submission reply".to_owned())?;
          job.task_id = Some(protocol.task_id(&value)?);
          job.phase = Phase::Running;
          return Ok(());
        }
        let completion = crate::utils::blocking::cpu(move || {
          if let Some(plan) = plan {
            plan.decode_audio(&reply.body)
          } else {
            protocol.0.decode_audio(&reply.body)
          }
        })
        .await
        .map_err(|e| e.to_string())??;
        match completion {
          crate::extensions::media_runtime::AudioCompletion::Inline { audio, metadata } => {
            job.artifacts =
              vec![blobs::save_upload(&directory, &audio).await.map_err(|e| e.to_string())?];
            job.timestamps =
              Some(blobs::save_upload(&directory, &metadata).await.map_err(|e| e.to_string())?);
            job.phase = Phase::Succeeded;
          }
          crate::extensions::media_runtime::AudioCompletion::Download { audio, subtitles } => {
            job.asset_url = Some(audio);
            job.subtitle_url = subtitles;
            job.phase = Phase::Downloading;
          }
        }
      } else {
        let stream = deadline
          .network(transport.execute_stream(&call))
          .await?
          .map_err(|_| "audio submission connection failed; outcome unknown".to_owned())?;
        job.artifacts = vec![
          save_stream(
            stream,
            &directory,
            kind,
            None,
            protocol.0.artifact_validator(None),
            Some(deadline),
          )
          .await?,
        ];
        job.phase = Phase::Succeeded;
      }
      Ok(())
    };
    let handle = app
      .lifecycle
      .while_open(|| {
        app.lifecycle.tasks.spawn(async move {
          // Neither a dropped HTTP caller nor a cancelled run can release the job, session,
          // publication or concurrency guards before the receipt writer is finished.
          let _guards = (lock, permit, owner, leases);
          submit(
            &path,
            job,
            reservation,
            || {
              worker.lifecycle.while_open(|| start.lock().unwrap().claim(&control)).unwrap_or(false)
            },
            paid,
          )
          .await
        })
      })
      .ok_or("server is shutting down")?;
    handle.await.map_err(|_| "submission worker stopped; inspect existing jobs before retrying")?
  }

  async fn reserve_job(&self, directory: &Path) -> Result<OwnedMutexGuard<()>, String> {
    // Count and register under one session lock. Network calls only start after it is released.
    let admission = self.locks.lock(directory).await;
    tokio::fs::create_dir_all(directory).await.map_err(|e| e.to_string())?;
    let mut entries = tokio::fs::read_dir(directory).await.map_err(|e| e.to_string())?;
    let mut active = 0;
    while let Some(entry) = entries.next_entry().await.map_err(|e| e.to_string())? {
      let path = entry.path();
      if path.extension().is_none_or(|ext| ext != "json") {
        continue;
      }
      let Ok(existing) = read_job::<Job>(&path).await else { continue };
      if matches!(existing.phase, Phase::Submitting | Phase::Running | Phase::Downloading) {
        active += 1;
        if active >= 256 {
          return Err("session active media job limit (256) reached".into());
        }
      }
    }
    Ok(admission)
  }

  async fn advance(
    &self,
    job: &mut Job,
    path: &Path,
    directory: &Path,
    accounts: &AccountRegistry,
    state: &State,
  ) -> Result<(), String> {
    if job.phase == Phase::Submitting {
      job.phase = Phase::OutcomeUnknown;
      job.error=Some("submission was interrupted; upstream may have completed it. Do not automatically resubmit.".into());
      save_job(path, job).await?;
      return Ok(());
    }
    if matches!(job.phase, Phase::Succeeded | Phase::Failed | Phase::OutcomeUnknown) {
      return Ok(());
    }
    let now = crate::utils::time::unix_seconds();
    if now < job.next_poll_at {
      return Ok(());
    }
    job.next_poll_at = now + 5;
    save_job(path, job).await?;
    if job.phase == Phase::Running
      || (job.phase == Phase::Downloading && job.error.is_some() && job.task_id.is_some())
    {
      let _status = self.status_permits.acquire().await.map_err(|e| e.to_string())?;
      let spec = preset(&job.service.preset).map_err(|e| e.to_string())?;
      let account_id =
        job.service.credential_id.as_deref().ok_or("media job has no bound account")?;
      let credentials = accounts
        .get(&format!("account:{account_id}"))
        .ok_or("media account unavailable; restore it to continue the existing job")?
        .client
        .get_credentials();
      if !spec.protocol.credentials_ready(credentials) {
        return Err("media account lacks required credentials".into());
      }
      let base =
        job.service.base_url.as_deref().filter(|v| !v.is_empty()).unwrap_or(&spec.base_url);
      let task = job.task_id.as_deref().ok_or("missing upstream task ID")?;
      let (route, draft) =
        spec.protocol.status_request(&job.service.model, task).map_err(|e| e.to_string())?;
      let call = spec.protocol.call(base, &route, credentials, draft).map_err(|e| e.to_string())?;
      let reply = state
        .transport(job.service.proxy_enabled, TransferProfile::Status)?
        .execute(&call)
        .await
        .map_err(|_| "task query connection failed; retry status, not generation".to_owned())?;
      if !reply.is_success() {
        return Err(format!("task query HTTP {}; retry status, not generation", reply.status));
      }
      let value: Value = serde_json::from_slice(&reply.body).map_err(|e| e.to_string())?;
      use crate::extension_host::media::VideoStatus;
      match spec.protocol.decode_status(&value).map_err(|e| e.to_string())? {
        VideoStatus::Complete(url) => {
          job.asset_url = Some(url);
          job.phase = Phase::Downloading;
        }
        VideoStatus::Failed => {
          job.phase = Phase::Failed;
          job.error = Some("upstream generation failed or was cancelled".into());
        }
        VideoStatus::Pending => {}
      }
      save_job(path, job).await?;
    }
    if job.phase == Phase::Downloading {
      let transport = state.transport(job.service.proxy_enabled, TransferProfile::Artifact)?;
      let _download = self.download_permits.acquire().await.map_err(|e| e.to_string())?;
      let spec = preset(&job.service.preset).map_err(|e| e.to_string())?;
      let trusted_base = job
        .service
        .base_url
        .as_deref()
        .filter(|base| !base.is_empty())
        .unwrap_or(&spec.base_url)
        .to_owned();
      // Streaming is shared infrastructure; the extension retains artifact validation and state.
      let result = async {
        if job.artifacts.is_empty() {
          let url = job.asset_url.as_deref().ok_or("missing artifact URL")?;
          let stream =
            crate::extensions::shared::artifacts::open_stream(&transport, url, &trusted_base)
              .await?;
          job.artifacts = vec![
            save_stream(
              stream,
              directory,
              job.kind,
              job.artifact_mime.as_deref(),
              spec.protocol.0.artifact_validator(job.artifact_mime.as_deref()),
              None,
            )
            .await?,
          ];
          // Persist audio independently so a subtitle failure/restart never repeats its download.
          save_job(path, job).await?;
        }
        if let Some(url) = job.subtitle_url.as_deref().filter(|_| job.timestamps.is_none()) {
          let client = state.transport(job.service.proxy_enabled, TransferProfile::Status)?;
          let bytes =
            crate::extensions::shared::artifacts::download(&client, url, "", &trusted_base).await?;
          let protocol = spec.protocol;
          let bytes = crate::utils::blocking::cpu(move || {
            protocol.0.validate_subtitles(&bytes)?;
            Ok::<_, String>(bytes)
          })
          .await
          .map_err(|e| e.to_string())??;
          job.timestamps =
            Some(blobs::save_upload(directory, &bytes).await.map_err(|e| e.to_string())?);
        }
        Ok::<_, String>(())
      }
      .await;
      match result {
        Ok(()) => {
          job.phase = Phase::Succeeded;
          job.error = None;
        }
        Err(error) => {
          job.error = Some(format!("{error}; call status to retry download without regenerating"));
        }
      }
      save_job(path, job).await?;
    }
    Ok(())
  }
}
async fn save_stream<S: ReplyStream>(
  stream: S,
  directory: &Path,
  kind: MediaKind,
  expected_mime: Option<&str>,
  validator: Option<media::Validator>,
  deadline: Option<SubmissionDeadline>,
) -> Result<blobs::Blob, String> {
  if !stream.is_success() {
    return Err(format!("media transfer HTTP {}", stream.get_status()));
  }
  let chunks = Box::pin(futures_util::stream::try_unfold(
    (stream, deadline),
    |(mut stream, mut deadline)| async move {
      let chunk = match deadline.as_mut() {
        Some(deadline) => deadline.network(stream.next()).await?,
        None => stream.next().await,
      }
      .map_err(|error| error.to_string())?;
      Ok::<_, String>(chunk.map(|chunk| (chunk, (stream, deadline))))
    },
  ));
  media::save_validated(
    directory,
    chunks,
    expected_mime.unwrap_or(kind.file_kind()),
    if kind == MediaKind::Video { 512 * 1024 * 1024 } else { 128 * 1024 * 1024 },
    validator,
  )
  .await
  .map_err(|e| e.to_string())
}
/// Keep the initial write and final receipt in the same writer. Never timeout or race the
/// atomic rename; only the network reads have a deadline.
async fn submit(
  path: &Path,
  mut job: Job,
  reservation: OwnedMutexGuard<()>,
  start: impl FnOnce() -> bool,
  paid: impl AsyncFnOnce(&mut Job) -> Result<(), String>,
) -> Result<Value, String> {
  save_job(path, &mut job).await?;
  drop(reservation);
  if !start() {
    job.phase = Phase::Failed;
    job.error = Some("cancelled before submission".into());
    save_job(path, &mut job).await?;
    return Ok(job.view());
  }
  if let Err(error) = paid(&mut job).await {
    job.phase = Phase::OutcomeUnknown;
    job.error = Some(error);
  }
  if let Err(error) = save_job(path, &mut job).await {
    eprintln!("media job {}: failed to record submission receipt: {error}", job.id);
    job.phase = Phase::OutcomeUnknown;
  }
  Ok(job.view())
}
async fn save_job(path: &Path, job: &mut Job) -> Result<(), String> {
  job.updated_at = crate::utils::time::unix_seconds();
  crate::extensions::shared::jobs::write(path, job.clone()).await
}
async fn read_job<T: serde::de::DeserializeOwned + Send + 'static>(
  path: &Path,
) -> Result<T, String> {
  crate::extensions::shared::jobs::read(path).await
}

/// Use only successful jobs owned by this session; never accept arbitrary upstream task IDs.
pub(super) async fn source_task(
  directory: &Path,
  id: &str,
  service: &MediaProvider,
) -> Result<String, String> {
  if !blobs::is_blob_id(id) {
    return Err("invalid source job_id".into());
  }
  let job: Job = read_job(&directory.join(".media-jobs").join(format!("{id}.json"))).await?;
  if job.phase != Phase::Succeeded
    || job.kind != MediaKind::Video
    || job.service.preset != service.preset
    || job.service.credential_id != service.credential_id
    || job.service.base_url != service.base_url
    || job.service.model != service.model
  {
    return Err("extension requires a successful video job from the same service/account".into());
  }
  job.task_id.ok_or("source job has no upstream task ID".into())
}
/// Read job records once per submission. Keep only URLs needed by a candidate service
/// for the requested inputs. A URL never crosses account, endpoint, preset or model.
async fn source_urls(
  directory: &Path,
  request: &Request,
  scope: &Scope,
  config: &MediaConfig,
) -> Result<BTreeMap<(String, String), BTreeMap<String, String>>, String> {
  let mut sources = BTreeMap::<(String, String), BTreeMap<String, String>>::new();
  if !request.inputs.iter().any(|input| input.blob_id.is_some()) {
    return Ok(sources);
  }
  let mut wanted = Vec::new();
  for (id, service) in &config.providers {
    if !service.enabled
      || !scope.accepts(&service.preset)
      || request.provider.as_ref().is_some_and(|p| p != id)
    {
      continue;
    }
    let model = request.model.as_ref().unwrap_or(&service.model);
    let Some(caps) =
      preset(&service.preset).ok().and_then(|p| p.protocol.video_capabilities(model))
    else {
      continue;
    };
    let blobs: std::collections::HashSet<_> = request
      .inputs
      .iter()
      .filter(|input| !caps.blob_inputs.iter().any(|kind| kind == input.role.media_type()))
      .filter_map(|input| input.blob_id.as_deref().filter(|id| blobs::is_blob_id(id)))
      .collect();
    if !blobs.is_empty() {
      wanted.push((id, service, model, blobs));
    }
  }
  if wanted.is_empty() {
    return Ok(sources);
  }
  let mut entries = match tokio::fs::read_dir(directory.join(".media-jobs")).await {
    Ok(entries) => entries,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(sources),
    Err(error) => return Err(error.to_string()),
  };
  while let Some(entry) = entries.next_entry().await.map_err(|error| error.to_string())? {
    if entry.path().extension().is_none_or(|ext| ext != "json") {
      continue;
    }
    let Ok(job) = read_job::<Job>(&entry.path()).await else { continue };
    let Some(url) = job.asset_url.filter(|_| job.phase == Phase::Succeeded) else { continue };
    let Some(account_id) = job.service.credential_id.as_deref() else { continue };
    for &(id, service, model, ref blobs) in &wanted {
      if job.service.preset != service.preset
        || !service.uses_account(account_id)
        || job.service.base_url != service.base_url
        || &job.service.model != model
      {
        continue;
      }
      for artifact in &job.artifacts {
        if blobs.contains(artifact.id.as_str()) {
          sources
            .entry((id.clone(), account_id.into()))
            .or_default()
            .entry(artifact.id.clone())
            .or_insert_with(|| url.clone());
        }
      }
    }
  }
  Ok(sources)
}

#[cfg(test)]
mod tests;
