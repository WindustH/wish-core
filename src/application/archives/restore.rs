//! Operator restoration of full, already cataloged durable archives.
mod files;
mod package;
use super::{App, Error, blocking, package_lock};
use crate::{
  application::session::{Descriptor, status::StatusView},
  session::Session,
  storage::{
    StorageError,
    management::restore::{Consumption, Destination, Placement, RestoreIntent},
  },
};
use package::{Package, Warnings, canonical_uuid, warn};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};

static RESTORE_WORK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
static REQUEST_KEYS: std::sync::LazyLock<
  crate::utils::keyed_lock::KeyedLocks<String, tokio::sync::Mutex<bool>>,
> = std::sync::LazyLock::new(Default::default);
const PARENT_FOLDER: &str = "archive.parent_folder_missing";
const PROVIDER: &str = "archive.provider_unavailable";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
  request_id: uuid::Uuid,
  preview_token: String,
  #[serde(default)]
  confirm_top_level: bool,
}
fn conflict() -> Error {
  Error::conflict("At least one original destination ID is occupied")
    .with_code("archive.restore_conflict")
}
fn stale() -> Error {
  Error::conflict("The restoration plan changed; review a new preview")
    .with_code("archive.restore_preview_stale")
}
fn busy() -> Error {
  Error::conflict("Restoration inspection capacity is busy; try again")
    .with_code("archive.restore_busy")
}
fn codified(error: &Error) -> Value {
  json!({"code":error.code(),"message":error.public_message(),"details":error.details})
}
fn interrupted() -> Error {
  Error::conflict("Restoration stopped before publication; the archive was not consumed")
    .with_code("archive.restore_interrupted")
}
fn digest(value: &impl Serialize) -> Result<String, Error> {
  let mut digest = Sha256::new();
  serde_json::to_writer(crate::utils::DigestWriter(&mut digest), value).map_err(Error::internal)?;
  Ok(hex::encode(digest.finalize()))
}
struct Plan {
  package: Package,
  destination: Destination,
  warnings: Warnings,
  result: Value,
  token: String,
}
fn sources(app: &App, id: &str) -> Result<Value, Error> {
  match app.management.restore_source(id) {
    Ok(manifest) => Ok(manifest),
    Err(crate::storage::repository_error::RepositoryError::Missing) => {
      if app.management.package(id, true, crate::utils::time::Timestamp::now().0).is_ok() {
        Err(package::unsupported())
      } else {
        Err(Error::not_found())
      }
    }
    Err(error) => Err(error.into()),
  }
}
fn plan(app: &App, id: &str) -> Result<Plan, Error> {
  let catalog = sources(app, id)?;
  if !crate::storage::management::restore::PLATFORM_SUPPORTED {
    return Err(package::platform_unsupported());
  }
  let package = Package::read(app, id, &catalog)?;
  let placements = package
    .members
    .iter()
    .map(|(id, member)| Placement {
      id: id.clone(),
      folder: member.folder.clone().filter(|_| member.descriptor.parent_id.is_none()),
      parent: member.descriptor.parent_id.clone(),
      pinned: member.pinned && member.descriptor.parent_id.is_none(),
    })
    .collect::<Vec<_>>();
  let destination = app.management.restore_destination(&placements, &package.folders)?;
  for target in placements.iter().map(|p| &p.id).chain(package.folders.iter().map(|f| &f.id)) {
    check_target(app, target)?;
  }
  let unavailable = unavailable_providers(app, &package);
  let mut warnings = package.validate_engine()?;
  warn(&mut warnings, PROVIDER, unavailable.len() as u64);
  warn(&mut warnings, PARENT_FOLDER, destination.detach.len() as u64);
  let token = token(id, &package, &destination, &warnings, &unavailable)?;
  let summary =
    warnings.iter().map(|(code, count)| json!({"code":code,"count":count})).collect::<Vec<_>>();
  let result = json!({"kind":package.kind,"root":package.root,"session_count":package.members.len(),"folder_count":package.folders.len(),"warnings":summary});
  Ok(Plan { package, destination, warnings, result, token })
}
fn token(
  id: &str,
  package: &Package,
  destination: &Destination,
  warnings: &Warnings,
  unavailable: &[&str],
) -> Result<String, Error> {
  digest(&(
    "wish-archive-restore-v1",
    id,
    &package.digest,
    &package.folders,
    destination,
    warnings,
    unavailable,
  ))
}
fn unavailable_providers<'a>(app: &App, package: &'a Package) -> Vec<&'a str> {
  let providers = app.get_providers();
  package
    .members
    .iter()
    .filter(|(_, member)| {
      !providers.get(&member.descriptor.provider).is_some_and(|p| p.config.enabled)
    })
    .map(|(id, _)| id.as_str())
    .collect()
}
fn verify_plan(app: &App, id: &str, plan: &Plan) -> Result<(), Error> {
  let dest =
    app.management.restore_destination(&plan.destination.placements, &plan.package.folders)?;
  let mut warnings = plan.warnings.clone();
  let unavailable = unavailable_providers(app, &plan.package);
  warnings.remove(PROVIDER);
  warn(&mut warnings, PROVIDER, unavailable.len() as u64);
  warnings.remove(PARENT_FOLDER);
  warn(&mut warnings, PARENT_FOLDER, dest.detach.len() as u64);
  if token(id, &plan.package, &dest, &warnings, &unavailable)? != plan.token {
    return Err(stale());
  }
  Ok(())
}
fn check_target(app: &App, id: &str) -> Result<(), Error> {
  if Session::restore_collision(&app.storage, id)?
    || files::exists(&app.data_dir.blobs(id))?
    || files::exists(&app.data_dir.shell(id))?
  {
    return Err(conflict());
  }
  Ok(())
}
fn check_cached(app: &App, id: &str) -> Result<(), Error> {
  // Engine owner claims are the final check and cover both live and retired slots. Session
  // admission locks are held on the mutation path, not by unattended preview.
  if Session::restore_collision(&app.storage, id)? {
    return Err(conflict());
  }
  Ok(())
}

pub async fn preview(app: &Arc<App>, id: String) -> Result<Value, Error> {
  if !canonical_uuid(&id) {
    return Err(Error::not_found());
  }
  let _permit = RESTORE_WORK.try_acquire().map_err(|_| busy())?;
  let app = app.clone();
  crate::application::error::package_work(true, move || {
    let mut plan = plan(&app, &id)?;
    plan.result["archive_id"] = json!(id);
    plan.result["preview_token"] = json!(plan.token);
    plan.result["requires_top_level_confirmation"] = json!(!plan.destination.detach.is_empty());
    Ok(plan.result)
  })
  .await
}
pub async fn status(app: &Arc<App>, request_id: String) -> Result<Value, Error> {
  let id = uuid::Uuid::parse_str(&request_id).map_err(|_| Error::not_found())?.to_string();
  let db = app.management.clone();
  blocking(move || Ok(db.restore_status(&id)?)).await
}
pub async fn submit(app: &Arc<App>, id: String, request: Request) -> Result<Value, Error> {
  if !canonical_uuid(&id) {
    return Err(Error::not_found());
  }
  let owner = app.clone();
  let request_id = request.request_id.to_string();
  let wait_fingerprint = digest(&(&id, &request))?;
  let wait_archive = id.clone();
  let mut operation = app
    .lifecycle
    .while_open(|| app.lifecycle.tasks.spawn(async move { execute(owner, id, request).await }))
    .ok_or_else(Error::shutting_down)?;
  // Preflight does not accept a request. Only after the durable in-progress row is visible
  // are we allowed to return 202 and let the explicit submission finish under the tracker.
  loop {
    tokio::select! {
      result=&mut operation=>return result.map_err(Error::internal)?,
      _=tokio::time::sleep(Duration::from_millis(400))=>{
        let lookup=request_id.clone();
        let db=app.management.clone();
        // The worker validates the fingerprint before accepting anything. Do not return rows for
        // a different body merely because another client used this key while we were waiting.
        let fingerprint=wait_fingerprint.clone();
        let archive=wait_archive.clone();
        if let Ok(Some(row))=blocking(move||Ok(db.restore_replay(&archive,&lookup,&fingerprint)?)).await
          && row["state"]=="in_progress" {return Ok(row);}
      }
    }
  }
}
async fn execute(app: Arc<App>, id: String, request: Request) -> Result<Value, Error> {
  let request_id = request.request_id.to_string();
  // Same-key preflight and capacity admission are serialized until the receipt is durable.
  // An exact replay after that is independent of the semaphore and every destination lock.
  let key_lock = REQUEST_KEYS.get(request_id.clone());
  let mut request_gate = match key_lock.clone().try_lock_owned() {
    Ok(lock) => lock,
    Err(_) => {
      test_gate("key_waiting", &request_id);
      key_lock.lock_owned().await
    }
  };
  let fingerprint = digest(&(&id, &request))?;
  let db = app.management.clone();
  let replay = (id.clone(), request_id.clone(), fingerprint.clone());
  if let Some(record) =
    blocking(move || Ok(db.restore_replay(&replay.0, &replay.1, &replay.2)?)).await?
  {
    return Ok(record);
  }
  if request.preview_token.len() != 64
    || !request.preview_token.bytes().all(|c| c.is_ascii_hexdigit())
  {
    return Err(stale());
  }
  if *request_gate {
    return Err(busy());
  }
  let _permit = RESTORE_WORK.try_acquire().map_err(|_| {
    // Coalesce overlapping submissions of a refused key as well. The lock is weak-indexed;
    // after this wave ends, it does not reserve anything or create a receipt.
    *request_gate = true;
    busy()
  })?;
  let archive = id.clone();
  let owner = app.clone();
  let plan = match crate::application::error::package_work(true, move || {
    test_gate("hold_plan", &archive);
    plan(&owner, &archive)
  })
  .await
  {
    Ok(plan) => plan,
    Err(error) => {
      let db = app.management.clone();
      let replay = (id.clone(), request_id.clone(), fingerprint.clone());
      if let Some(result) =
        blocking(move || Ok(db.restore_replay(&replay.0, &replay.1, &replay.2)?)).await?
      {
        return Ok(result);
      }
      return Err(error);
    }
  };
  if plan.token != request.preview_token {
    return Err(stale());
  }
  if !plan.destination.detach.is_empty() && !request.confirm_top_level {
    return Err(
      Error::conflict("Confirm the affected placements at top level")
        .with_code("archive.restore_confirmation_required"),
    );
  }
  let targets = plan.package.members.keys().cloned().collect::<Vec<_>>();
  // Same sorted draft -> open order as a group release. Creations and draft upload lock those
  // same namespaces; the management transaction serializes folder edits and external parents.
  let mut lock_ids =
    targets.iter().chain(plan.package.folders.iter().map(|folder| &folder.id)).collect::<Vec<_>>();
  lock_ids.sort_unstable();
  let mut guards = Vec::with_capacity(lock_ids.len());
  for target in lock_ids {
    let locked = async {
      let draft = crate::application::draft_uploads::lock_owner(&app, target).await;
      let opening = app.lock_session_open(target).await;
      (draft, opening)
    };
    guards
      .push(tokio::time::timeout(Duration::from_secs(15), locked).await.map_err(|_| conflict())?);
  }
  let intent =
    RestoreIntent { archive_id: id, request_id, targets, nonce: uuid::Uuid::new_v4().to_string() };
  crate::application::error::package_work(true, move || {
    let _guards = guards;
    let lock = package_lock(&intent.archive_id);
    {
      let _package = lock.lock().map_err(Error::internal)?;
      if let Some(value) =
        app.management.restore_replay(&intent.archive_id, &intent.request_id, &fingerprint)?
      {
        return Ok(value);
      }
      verify_plan(&app, &intent.archive_id, &plan)?;
      for target in
        intent.targets.iter().chain(plan.package.folders.iter().map(|folder| &folder.id))
      {
        check_target(&app, target)?;
      }
      if let Some(replay) = app.management.begin_restore(
        &intent,
        &fingerprint,
        &plan.package.digest,
        plan.package.size,
      )? {
        return Ok(replay);
      }
    }
    drop(request_gate);
    // While staging the durable intent excludes another restore or DELETE, without blocking
    // receipt polling or precommit downloads. Reacquire the package lock before consuming.
    let outcome = install(&app, &intent, plan);
    if let Err(error) = outcome {
      // If the SQLite commit result itself was uncertain, consult the durable state before any
      // rollback. Leave an unclassifiable journal for startup rather than deleting guessed data.
      let current = app.management.restore_status(&intent.request_id)?;
      if current["state"] == "restored" {
        return Ok(current);
      }
      if current["state"] == "in_progress" {
        rollback(&app, &intent)?;
        app.management.fail_restore(&intent.request_id, &codified(&error))?;
      }
      return Err(error);
    }
    Ok(app.management.restore_status(&intent.request_id)?)
  })
  .await
}
fn install(app: &App, intent: &RestoreIntent, mut plan: Plan) -> Result<(), Error> {
  let stage = files::create_stage(app, intent)?;
  plan.package.materialize(app, &stage)?;
  files::prepare(app, intent, &stage)?;
  fault("staged");
  let lock = package_lock(&intent.archive_id);
  let _package = lock.lock().map_err(Error::internal)?;
  verify_plan(app, &intent.archive_id, &plan)?;
  plan.package.recheck_file(app, &intent.archive_id)?;
  for id in &intent.targets {
    check_cached(app, id)?;
  }
  let rows = std::mem::take(&mut plan.package.rows);
  Session::restore_rows(&app.storage, rows, Some(intent.nonce.clone())).map_err(
    |error| match error {
      crate::session::SessionError::Storage(
        StorageError::AlreadyExists(_) | StorageError::AlreadyOpen(_),
      ) => conflict(),
      other => Error::internal(other),
    },
  )?;
  files::install(app, intent, &stage)?;
  let mut sessions = Vec::with_capacity(intent.targets.len());
  for (id, member) in &plan.package.members {
    let descriptor = safe_descriptor(app, member.descriptor.clone(), &plan.package);
    let session = Session::load(app.storage.clone(), id).map_err(Error::internal)?;
    sessions
      .push((id.clone(), json!({"session":descriptor,"status":StatusView::restored(&session)})));
  }
  // FULL checkpoint syncs the engine WAL and database, even though ordinary commits use NORMAL.
  // The filesystem side has synced payloads and affected directories before this barrier.
  app.storage.restore_flush()?;
  files::remove_stage(app, intent)?;
  if app.lifecycle.stop.is_cancelled() {
    return Err(interrupted());
  }
  fault("before_publish");
  for folder in &plan.package.folders {
    check_target(app, &folder.id)?;
  }
  verify_plan(app, &intent.archive_id, &plan)?;
  app.management.publish_restore(
    intent,
    &plan.package.digest,
    plan.package.size,
    &plan.destination,
    &plan.package.folders,
    &sessions,
    &plan.result,
  )?;
  fault("published");
  let session_ids: Vec<_> = sessions.iter().map(|(id, _)| id).collect();
  let _ = app.events.send(json!({"type":"archive_restored","archive_id":intent.archive_id,
    "request_id":intent.request_id,"session_ids":session_ids}));
  let _ = app.events.send(json!({"type":"list_changed"}));
  let item = Consumption {
    archive_id: intent.archive_id.clone(),
    request_id: intent.request_id.clone(),
    sha256: plan.package.digest,
    bytes: plan.package.size,
  };
  if let Err(error) = files::consume(app, &item) {
    eprintln!("archive restore cleanup pending {}: {error}", item.archive_id);
  }
  Ok(())
}
fn safe_descriptor(app: &App, mut desc: Descriptor, package: &Package) -> Descriptor {
  desc.initial_input_digest = None;
  desc.initial_settings_digest = None;
  desc.pending_selection = None;
  desc.shell_override = None;
  if desc.created_by.as_ref().is_some_and(|id| !package.members.contains_key(id)) {
    desc.created_by = None;
  }
  desc.cwd = app.data_dir.shell(&desc.id).join(".restore-workdir");
  desc.temp_dir = Some(desc.cwd.join("wish-core").join(&desc.id));
  for switch in [
    &mut desc.tools.shell,
    &mut desc.tools.browser,
    &mut desc.tools.mcp,
    &mut desc.tools.web_fetch,
    &mut desc.tools.web_search,
    &mut desc.tools.sessions,
    &mut desc.tools.skills,
    &mut desc.tools.image_generate,
    &mut desc.tools.video_generate,
    &mut desc.tools.audio_generate,
    &mut desc.tools.audio_transcribe,
    &mut desc.tools.blob,
  ] {
    *switch = false;
  }
  desc
}
fn rollback(app: &App, intent: &RestoreIntent) -> Result<(), Error> {
  files::assert_intent(intent)?;
  // Never replay an archival/deletion journal over published sessions; an unpublished staging
  // record only authorizes deleting the engine namespace and FS directories marked by its nonce.
  for id in &intent.targets {
    if app.management.exists(id)? {
      return Err(Error::internal("restore stage overlaps a live session"));
    }
  }
  Session::discard_restore(&app.storage, intent.targets.clone(), intent.nonce.clone())?;
  app.storage.restore_flush()?;
  files::rollback(app, intent)
}
pub(super) async fn recover(app: &Arc<App>) -> Result<(), Error> {
  let app = app.clone();
  blocking(move || {
    for intent in app.management.restore_intents()? {
      rollback(&app, &intent)?;
      app.management.fail_restore(&intent.request_id, &codified(&interrupted()))?;
    }
    retry_cleanup(&app)
  })
  .await
}
fn retry_cleanup(app: &App) -> Result<(), Error> {
  for item in app.management.restore_cleanups()? {
    let lock = package_lock(&item.archive_id);
    let _package = lock.lock().map_err(Error::internal)?;
    if let Err(error) = files::consume(app, &item) {
      eprintln!("archive restore cleanup pending {}: {error}", item.archive_id);
    }
  }
  Ok(())
}
pub(super) async fn reap(app: &Arc<App>) -> Result<(), Error> {
  let app = app.clone();
  blocking(move || retry_cleanup(&app)).await
}

// Explicitly opted-in test binaries only. The environment cannot engage a failpoint in production.
fn fault(point: &str) {
  #[cfg(feature = "restore-test-faults")]
  {
    if std::env::var("WISH_RESTORE_TEST_FAULT").as_deref() == Ok(point) {
      std::process::exit(91);
    }
    if point == "staged"
      && std::env::var("WISH_RESTORE_TEST_FAULT").as_deref() == Ok("hold_staged")
      && let Some(path) = std::env::var_os("WISH_RESTORE_TEST_GATE")
    {
      let path = std::path::PathBuf::from(path);
      if std::fs::write(path.with_extension("ready"), []).is_ok() {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while std::time::Instant::now() < deadline && !path.exists() {
          std::thread::sleep(Duration::from_millis(15));
        }
      }
    }
  }
  let _ = point;
}

fn test_gate(point: &str, id: &str) {
  #[cfg(feature = "restore-test-faults")]
  if std::env::var("WISH_RESTORE_TEST_FAULT").as_deref() == Ok("hold_plan")
    && let Some(path) = std::env::var_os("WISH_RESTORE_TEST_GATE")
  {
    let path = std::path::PathBuf::from(path);
    let marker = path.with_extension(format!("{id}.{point}"));
    if std::fs::write(marker, []).is_ok() && point == "hold_plan" {
      let deadline = std::time::Instant::now() + Duration::from_secs(20);
      while std::time::Instant::now() < deadline && !path.exists() {
        std::thread::sleep(Duration::from_millis(15));
      }
    }
  }
  let _ = (point, id);
}
