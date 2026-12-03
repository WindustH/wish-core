//! Open sessions. A `SessionSlot` holds one while the server runs: the engine's session behind a
//! lock, a sender and a reader beside it, and the descriptor - the application's own record of the session:
//! its name, provider, working directory and tool switches. The descriptor and the session's
//! status together are its index record, which the session list reads.
//!
//! - `run` starts, schedules and interrupts operations, and runs them;
//! - `status` keeps the status the API reports, and turns engine events into web events;
//! - `selection` changes provider and model, now or at an operation's next boundary;
//! - `tools` holds the built-in tools and the switches that decide which a session has.
mod live;
mod run;
pub mod selection;
pub(super) mod status;
mod tools;
mod working_directory;
pub(crate) use tools::{BlobPublication, PublishedOutcome};

pub use super::capabilities::{ToolChanges, ToolSwitches};
use crate::storage::management::ManagementStore;
pub use run::Operation;
pub use status::web_event;

use crate::application::{
  app::App,
  config::ShellSettings,
  error::{ApplicationError, blocking},
};
use crate::{
  executor::ExecutionControl,
  protocol::Message,
  session::{EntryId, Session, SessionConfig, SessionReader, SessionSender, SettingsCommit},
  task::{ShellCommand, TaskConfig},
  utils::time::Timestamp,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use status::SessionStatus;
use std::{
  path::PathBuf,
  sync::{
    Arc, Mutex, RwLock, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
  },
};
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tools::SessionTools;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Descriptor {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub initial_input_digest: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub initial_settings_digest: Option<String>,
  /// A provider and config chosen while an operation ran, applied at its next boundary.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub pending_selection: Option<selection::PendingSelection>,
  /// The session that made this one with `wish session create`, which may configure and delete
  /// it; absent for one the user made.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub created_by: Option<String>,
  /// Display relationship only. `created_by` determines who may manage this session.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub parent_id: Option<String>,
  pub name: String,
  pub updated_at: u64,
  /// Advanced by every edit through `edit_descriptor`, which an `If-Match` header names.
  pub revision: u64,
  pub id: String,
  pub provider: String,
  pub cwd: PathBuf,
  /// Allocated once; old records acquire a scratch directory when first opened.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub temp_dir: Option<PathBuf>,
  /// Which optional built-in tools the session has.
  pub tools: ToolSwitches,
  /// This session's own shell; absent while it follows the application's.
  #[serde(rename = "shell_command", default, skip_serializing_if = "Option::is_none")]
  pub shell_override: Option<ShellSettings>,
  pub created_at: u64,
}
impl Descriptor {
  fn stamp(&mut self) {
    self.updated_at = self.updated_at.max(Timestamp::now().0);
  }
  fn settings_commit(&self) -> SettingsCommit {
    SettingsCommit {
      revision: self.revision,
      updated_at: self.updated_at,
      name: self.name.clone(),
      provider: self.provider.clone(),
      pending: self.pending_selection.as_ref().map(|p| (p.provider.clone(), p.config.clone())),
    }
  }
  /// Replay only newer committed settings; a later catalog edit already contains these settings
  /// or intentionally changed them. The catalog still owns placement, permissions and resources.
  pub(super) fn restore_settings_commit(&mut self, commit: Option<&SettingsCommit>) -> bool {
    let Some(commit) = commit.filter(|commit| commit.revision > self.revision) else {
      return false;
    };
    self.name.clone_from(&commit.name);
    self.provider.clone_from(&commit.provider);
    self.pending_selection = commit.pending.as_ref().map(|(provider, config)| {
      selection::PendingSelection { provider: provider.clone(), config: config.clone() }
    });
    self.revision = commit.revision;
    self.updated_at = self.updated_at.max(commit.updated_at);
    true
  }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSession {
  #[serde(default)]
  pub first_input: Option<super::input::InitialInput>,
  #[serde(default)]
  pub custom_instructions: CreateInstruction,
  #[serde(skip)]
  pub inherited_legacy_instructions: bool,
  /// The session making this one through `wish session`, which may then configure and delete it.
  #[serde(skip)]
  pub created_by: Option<String>,
  /// Set only by the authenticated bridge, never by deserializing a public create request.
  #[serde(skip)]
  pub parent_id: Option<String>,
  #[serde(default)]
  pub initial_messages: Vec<Message>,
  /// Where each initial message came from, when it came from another session (a fork); missing
  /// origins are `Imported`.
  #[serde(skip)]
  pub initial_origins: Vec<crate::session::EntryOrigin>,
  #[serde(default)]
  pub name: String,
  pub provider: String,
  pub config: SessionConfig,
  pub cwd: PathBuf,
  /// Optional tools to switch from the API defaults: no shell and no web search, `ask_user` and
  /// MCP on.
  #[serde(default)]
  pub tools: ToolChanges,
  #[serde(default)]
  pub metadata: Value,
  /// The folder the session goes in; none for the root of the list.
  #[serde(default)]
  pub folder: Option<String>,
}

/// Distinguish omitted from malformed. Validate at the application boundary so null is a
/// typed 400 without changing the existing extractor contract for other create fields.
#[derive(Default)]
pub enum CreateInstruction {
  #[default]
  Omitted,
  Text(String),
  Invalid,
}
impl<'de> Deserialize<'de> for CreateInstruction {
  fn deserialize<D: serde::Deserializer<'de>>(value: D) -> Result<Self, D::Error> {
    Ok(match Value::deserialize(value)? {
      Value::String(text) => Self::Text(text),
      _ => Self::Invalid,
    })
  }
}
impl From<Option<String>> for CreateInstruction {
  fn from(text: Option<String>) -> Self {
    text.map_or(Self::Omitted, Self::Text)
  }
}
impl CreateInstruction {
  pub(super) fn take_text(self) -> Result<Option<String>, ApplicationError> {
    match self {
      Self::Omitted => Ok(None),
      Self::Text(text) => Ok(Some(text)),
      Self::Invalid => Err(ApplicationError::invalid("custom_instructions must be a string")),
    }
  }
}

pub struct SessionSlot {
  descriptor: Arc<RwLock<Descriptor>>,
  pub(super) management: Arc<ManagementStore>,
  /// The application's events, where the session list hears of changes.
  global_events: broadcast::Sender<Value>,
  /// Advanced by every interrupt: a run scheduled before one does not start after it.
  schedule_epoch: AtomicU64,
  pub(super) last_access: AtomicU64,
  deleted: AtomicBool,
  pub(super) session: Arc<AsyncMutex<Session>>,
  /// Serializes descriptor edits, which never wait for an operation.
  pub(super) update_lock: Arc<AsyncMutex<()>>,
  /// Queues input while an operation holds the session.
  pub(super) sender: SessionSender,
  /// Reads the session's history and lists while an operation holds it.
  pub(super) reader: SessionReader,
  pub(super) tools: SessionTools,
  /// The command this session's shell tool starts, whether or not the tool is on.
  effective_shell: Arc<RwLock<ShellCommand>>,
  /// The session's blobs: attachments, generated media and transcripts.
  pub(super) blob_dir: PathBuf,
  /// What this session's shell shows the MCP bridge; made anew each time the session opens, since
  /// its shells do not outlive the process.
  pub(super) bridge_token: String,
  tasks: tokio_util::task::TaskTracker,
  pub(super) app: Weak<App>,
  pub(super) aliases: Arc<super::env_aliases::Aliases>,
  /// Upload/link publication (including visible membership) must finish before reclamation.
  pub(super) blob_publication: Arc<tokio::sync::RwLock<()>>,
  /// Separate from file publication: cleanup and export do not close tool admission.
  pub(super) admission: Arc<tokio::sync::RwLock<()>>,
  /// This session's live events, for `GET /sessions/{id}/events`.
  pub(super) events: broadcast::Sender<Value>,
  live: Arc<Mutex<live::LivePreview>>,
  affinity: super::account_pool::Affinity,
  incremental: super::session_model::TurnHistory,
  instruction_state: Arc<Mutex<super::model_observation::InstructionState>>,
  status: Mutex<SessionStatus>,
  observation: Mutex<status::ObservationState>,
  /// The running operation's, while one runs.
  control: Mutex<Option<ExecutionControl>>,
  // Serializes admission, new app input, cancellation, stop, and real operation settlement.
  delivery: Mutex<run::DeferredDelivery>,
}
impl SessionSlot {
  pub async fn open(
    app: &Arc<App>,
    mut descriptor: Descriptor,
    mut session: Session,
  ) -> Result<Arc<Self>, ApplicationError> {
    let acquired_temp_dir = descriptor.temp_dir.is_none();
    let temp_dir = match &descriptor.temp_dir {
      Some(path) => path.clone(),
      None => super::session_temp::allocate(&descriptor.id)?,
    };
    super::session_temp::ensure(&temp_dir).await?;
    descriptor.temp_dir = Some(temp_dir.clone());
    let data = app.data_dir.clone();
    let owner = descriptor.id.clone();
    let storage = app.storage.clone();
    blocking(move || Ok(super::library::ensure(&data, &storage, &owner)?)).await?;
    if !session.get_state().is_stable() {
      session.settle_interrupted().map_err(ApplicationError::internal)?;
    }
    // A session's own shell wins; otherwise it starts from the application's and
    // follows later saves (see `follow_global_shell`). An override that no longer
    // resolves (the program was removed) falls back to the application's.
    let proxy = app.config_file.lock().await.config.proxy.clone();
    let own = descriptor.shell_override.as_ref().and_then(|settings| settings.resolve(&proxy).ok());
    let effective_shell =
      Arc::new(RwLock::new(own.unwrap_or_else(|| app.shell.read().unwrap().clone())));
    let mut shell_config = TaskConfig::new(&descriptor.cwd, app.data_dir.shell(&descriptor.id));
    shell_config.command = Arc::clone(&effective_shell);
    let bridge_token =
      format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
    // Set whatever the switches say: the bridge checks them, and the environment stays as it is.
    shell_config.env.extend(app.bridge.shell_environment(&descriptor.id, &bridge_token));
    shell_config.env.insert("WISH_TMPDIR".into(), temp_dir.to_string_lossy().into_owned());
    let blob_dir = std::path::absolute(app.data_dir.blobs(&descriptor.id))
      .map_err(ApplicationError::internal)?;
    let alias_directory = blob_dir.clone();
    let aliases = blocking(move || super::env_aliases::Aliases::open(&alias_directory)).await?;
    aliases
      .environment
      .write()
      .unwrap()
      .insert("WISH_TMPDIR".into(), temp_dir.to_string_lossy().into_owned());
    shell_config.live_env = aliases.environment.clone();
    let alias_notice = aliases.needs_notice();
    let switches = descriptor.tools;
    let mut status = SessionStatus::read(&session);
    if let Some(run) = session.last_run() {
      let storage = app.storage.clone();
      let key = Session::build_key(&descriptor.id);
      status.unseen_completion = blocking(move || Ok(storage.chat_run_projection(key, false)?))
        .await?
        .filter(|projection| projection.run == run)
        .and_then(|projection| projection.unseen);
    }
    let status = Mutex::new(status);
    let delivery = run::DeferredDelivery::reopened(&session)?;
    let (events, _) = broadcast::channel(256);
    let slot = Arc::new_cyclic(|slot| Self {
      tools: SessionTools::new(slot.clone(), shell_config, &session, &descriptor.id),
      descriptor: Arc::new(RwLock::new(descriptor)),
      management: app.management.clone(),
      global_events: app.events.clone(),
      schedule_epoch: AtomicU64::new(0),
      last_access: AtomicU64::new(app.started.elapsed().as_secs()),
      deleted: AtomicBool::new(false),
      sender: session.create_sender(),
      reader: session.reader().clone(),
      session: Arc::new(AsyncMutex::new(session)),
      update_lock: Arc::new(AsyncMutex::new(())),
      effective_shell,
      blob_dir,
      aliases,
      blob_publication: Default::default(),
      admission: Default::default(),
      bridge_token,
      tasks: app.lifecycle.tasks.clone(),
      app: Arc::downgrade(app),
      events,
      live: Arc::new(Mutex::new(live::LivePreview::default())),
      incremental: Default::default(),
      affinity: Default::default(),
      instruction_state: Default::default(),
      status,
      observation: Default::default(),
      control: Mutex::new(None),
      delivery: Mutex::new(delivery),
    });
    if acquired_temp_dir || alias_notice {
      slot.environment_notice(&slot.effective_shell.read().unwrap(), &slot.get_descriptor().cwd)?;
    }
    if alias_notice {
      let aliases = slot.aliases.clone();
      blocking(move || aliases.mark_announced()).await?;
    }
    super::background_tools::recover(&slot).await?;
    slot.tools.switch(switches).await?;
    // History must remain accessible even if both the checkout and the default are gone.
    // Execution reports the recovery error; a valid default is adopted here immediately.
    if let Err(error) = slot.ensure_working_directory().await {
      eprintln!("session working directory: {error}");
    }
    Ok(slot)
  }
  /// Called under the application's cache lock, with no external slot or session owner.
  /// Live streams, runs, schedulers and background completion workers keep their resources pinned.
  pub(super) fn can_unload(&self) -> bool {
    Arc::strong_count(&self.session) == 1
      && Arc::strong_count(&self.admission) == 1
      && self.events.receiver_count() == 0
      && self.control.lock().unwrap().is_none()
      && !self.tools.background.is_active()
      && self.tools.browser.can_unload()
      && self.tools.tasks().is_none_or(crate::task::TaskManager::can_unload)
      && self.session.try_lock().is_ok_and(|session| session.get_state().is_stable())
  }
  pub fn get_descriptor(&self) -> Descriptor {
    self.descriptor.read().unwrap().clone()
  }
  /// Edits the descriptor, checking the revision an `If-Match` header names. The edit works on a
  /// copy, which the session takes - a revision on, stamped now - once the index holds it.
  pub fn edit_descriptor(
    &self,
    if_match: Option<&str>,
    edit: impl FnOnce(&mut Descriptor) -> Result<(), ApplicationError>,
  ) -> Result<(), ApplicationError> {
    let mut descriptor = self.descriptor.write().unwrap();
    self.require_live()?;
    expect_revision(if_match, descriptor.revision)?;
    let mut next = descriptor.clone();
    edit(&mut next)?;
    next.revision += 1;
    next.stamp();
    self.management.save(&self.index_record(&next))?;
    *descriptor = next;
    drop(descriptor);
    self.announce_change();
    Ok(())
  }
  /// Commit settings and their revision at one durable point in the engine. Readers and
  /// other descriptor writers cannot see the edit without its new revision. The catalog
  /// mirror may fail after commit; that cannot turn an accepted edit into a reported failure.
  pub(super) fn edit_settings(
    &self,
    session: &mut Session,
    if_match: Option<&str>,
    config: Option<SessionConfig>,
    metadata: Option<Value>,
    custom: Option<String>,
    edit: impl FnOnce(&mut Descriptor),
  ) -> Result<(), ApplicationError> {
    let mut descriptor = self.descriptor.write().unwrap();
    self.require_live()?;
    expect_revision(if_match, descriptor.revision)?;
    let mut next = descriptor.clone();
    edit(&mut next);
    next.revision = next
      .revision
      .checked_add(1)
      .filter(|n| i64::try_from(*n).is_ok())
      .ok_or_else(|| ApplicationError::internal("session revision exhausted"))?;
    next.stamp();
    session.edit_settings(config, metadata, custom, next.settings_commit())?;
    self.refresh_status(session);
    *descriptor = next;
    if let Err(error) = self.management.save(&self.index_record(&descriptor)) {
      eprintln!("publishing committed session settings: {error}");
    }
    drop(descriptor);
    self.announce_change();
    Ok(())
  }
  /// Refuses an edit made against a revision the descriptor has moved past.
  pub fn check_revision(&self, if_match: Option<&str>) -> Result<(), ApplicationError> {
    expect_revision(if_match, self.descriptor.read().unwrap().revision)
  }
  /// Marks the session as just used - a user message or answer arrived - and saves the index, so
  /// the session list, ordered by `updated_at`, brings it to the top at once.
  pub fn touch(&self) -> Result<(), ApplicationError> {
    self.descriptor.write().unwrap().stamp();
    self.persist_index()
  }
  /// The session as the API shows it.
  pub fn describe(&self) -> Value {
    let mut record = self.detail_record(&self.descriptor.read().unwrap());
    project_record(&mut record);
    record
  }
  /// Relationship aggregates are fetched for detail views, never during high-frequency index writes.
  pub(super) fn describe_relationships(&self) -> Result<Value, ApplicationError> {
    let descriptor = self.descriptor.read().unwrap();
    self.require_live()?;
    let info = self.management.relationship_info(&descriptor.id)?;
    let mut record = self.detail_record(&descriptor);
    project_record(&mut record);
    record["parent_id"] = json!(info.parent_id);
    record["parent_name"] = json!(info.parent_name);
    record["children"] = info.children;
    record["depth"] = json!(info.depth);
    if info.missing_ancestor {
      record["warnings"] = json!(["session ancestry truncated at missing parent"]);
    }
    Ok(record)
  }
  /// The session as the index keeps it: the provider it actually uses, which a restart may still
  /// need to translate an encrypted compaction item before a pending selection applies, and the
  /// status as the API shows it.
  fn index_record(&self, descriptor: &Descriptor) -> Value {
    json!({"session":descriptor,"status":self.view_status(descriptor)})
  }
  fn detail_record(&self, descriptor: &Descriptor) -> Value {
    let status = self.view_status(descriptor);
    let mut record = json!({"session":descriptor,"status":status});
    record["status"]["custom_instructions"] = json!(status.status.custom_instructions);
    record
  }
  /// Saves the index record, and tells the session list.
  pub fn persist_index(&self) -> Result<(), ApplicationError> {
    self.persist_index_in(None)
  }
  pub(super) fn persist_index_in(
    &self,
    initial_folder: Option<&str>,
  ) -> Result<(), ApplicationError> {
    let descriptor = self.descriptor.read().unwrap();
    self.require_live()?;
    let record = self.index_record(&descriptor);
    if let Some(folder) = initial_folder {
      self.management.save_in_folder(&record, folder)?;
    } else {
      self.management.save(&record)?;
    }
    drop(descriptor);
    self.announce_change();
    Ok(())
  }
  pub(super) fn announce_change(&self) {
    self.announce_relationship_change(None);
  }
  fn announce_relationship_change(&self, previous: Option<Option<String>>) {
    let descriptor = self.get_descriptor();
    // Never expose raw shell environment values on the global event stream.
    let mut record = json!({"session":descriptor});
    project_record(&mut record);
    // Keep broadcast order relative to status writes, not just snapshot acquisition order.
    let status = self.status.lock().unwrap();
    let mut event = json!({"type":"session_changed", "id":descriptor.id,
      "parent_id":descriptor.parent_id, "session":record["session"].take(),
      "status":status.activity()});
    if let Some(previous) = previous {
      event["previous_parent_id"] = json!(previous);
    }
    let _ = self.global_events.send(event);
  }
  /// Hold the same descriptor lock as status/index publication until the catalog and
  /// live descriptor agree. A concurrent status write must never restore the former parent.
  pub(super) fn set_parent(&self, parent: Option<&str>) -> Result<(), ApplicationError> {
    let mut descriptor = self.descriptor.write().unwrap();
    self.require_live()?;
    // set_parent allocates a revision from the catalog. Catch it up first so it cannot reuse
    // a revision already committed in the engine while the mirror was unavailable.
    self.management.save(&self.index_record(&descriptor))?;
    let changed = self.management.set_parent(&descriptor.id, parent)?;
    let updated_at = changed["updated_at"]
      .as_u64()
      .ok_or_else(|| ApplicationError::internal("invalid session timestamp"))?;
    let revision = changed["revision"]
      .as_u64()
      .ok_or_else(|| ApplicationError::internal("invalid session revision"))?;
    let previous = std::mem::replace(&mut descriptor.parent_id, parent.map(str::to_owned));
    descriptor.updated_at = updated_at;
    descriptor.revision = revision;
    drop(descriptor);
    self.announce_relationship_change(Some(previous));
    Ok(())
  }
  /// Takes a change made to the session: refreshes its status and index record, and returns the
  /// session as the API shows it.
  pub fn publish(&self, session: &Session) -> Result<Value, ApplicationError> {
    self.refresh_status(session);
    self.persist_index()?;
    Ok(self.describe())
  }
  /// Queues a message for the session's next run.
  pub async fn enqueue(self: &Arc<Self>, message: Message) -> Result<EntryId, ApplicationError> {
    let publication = self.publication().await?;
    self.enqueue_published(message, publication).await
  }
  /// Keep the caller's publication guard through durable enqueue. Reacquiring a read
  /// guard after copying peer resources could deadlock behind a waiting cleanup writer.
  pub(super) async fn enqueue_published(
    self: &Arc<Self>,
    message: Message,
    publication: tokio::sync::OwnedRwLockReadGuard<()>,
  ) -> Result<EntryId, ApplicationError> {
    self
      .enqueue_input(message, crate::session::InputMode::Steer, None, publication, false)
      .await
      .map(|(entry, _)| entry)
  }
  pub(super) async fn enqueue_input(
    self: &Arc<Self>,
    mut message: Message,
    mode: crate::session::InputMode,
    request: Option<(uuid::Uuid, String)>,
    publication: tokio::sync::OwnedRwLockReadGuard<()>,
    user_submission: bool,
  ) -> Result<(EntryId, bool), ApplicationError> {
    let admission = self.admit()?;
    let slot = self.clone();
    super::model_images::retain_input(&self.blob_dir, &mut message).await?;
    blocking(move || {
      let _guards = (admission, publication);
      if user_submission && let Some(app) = slot.app.upgrade() {
        // Register the scheduler alongside publication, even if the HTTP caller disconnects.
        slot.enqueue_and_schedule(&app, message, mode, request)
      } else {
        Ok(slot.sender.enqueue_input(message, mode, request)?)
      }
    })
    .await
  }
  /// Destructive packaging is the only writer. Never queue a new launch behind it.
  pub(super) fn admit(&self) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, ApplicationError> {
    let guard = self.admission.clone().try_read_owned().map_err(|_| {
      ApplicationError::conflict("session is being archived")
        .with_code(super::error::SESSION_ARCHIVING)
    })?;
    self.require_live()?;
    Ok(guard)
  }
  pub fn check_admission(&self) -> Result<(), ApplicationError> {
    self.admit().map(drop)
  }
  /// Fail fast during archive, but preserve ordinary file writers' wait semantics.
  /// Once acquired, publication itself excludes archive preparation until dropped.
  pub(super) async fn publication(
    &self,
  ) -> Result<tokio::sync::OwnedRwLockReadGuard<()>, ApplicationError> {
    self.check_admission()?;
    let publication = self.blob_publication.clone().read_owned().await;
    self.require_live()?;
    Ok(publication)
  }
  pub fn require_live(&self) -> Result<(), ApplicationError> {
    if self.deleted.load(Ordering::Acquire) { Err(ApplicationError::not_found()) } else { Ok(()) }
  }
  /// Marks the session deleted: from now on it is not found.
  /// Commit removal from the management index while excluding all index writers.
  pub(super) fn commit_archive(
    &self,
    commit: impl FnOnce() -> Result<(), ApplicationError>,
  ) -> Result<(), ApplicationError> {
    Self::commit_removals(&[self], commit)
  }

  /// Callers pass slots in session ID order. Keep every index writer excluded through commit.
  pub(super) fn commit_removals(
    slots: &[&Self],
    commit: impl FnOnce() -> Result<(), ApplicationError>,
  ) -> Result<(), ApplicationError> {
    let _descriptors: Vec<_> = slots.iter().map(|slot| slot.descriptor.write().unwrap()).collect();
    for slot in slots {
      slot.require_live()?;
    }
    commit()?;
    for slot in slots {
      slot.deleted.store(true, Ordering::Release);
    }
    Ok(())
  }
}

/// Projects persisted records for API readers, hiding environment values and showing pending
/// model selections. The durable record retains the actual shell values for restart and fork.
pub fn project_record(record: &mut Value) {
  if let Some(descriptor) = record.get_mut("session").and_then(Value::as_object_mut) {
    descriptor.remove("initial_settings_digest");
  }
  if let Some(env) = record.pointer_mut("/session/shell_command/env").and_then(Value::as_object_mut)
  {
    for value in env.values_mut() {
      if value.as_str().is_some_and(|value| !value.is_empty()) {
        *value = json!("<redacted>");
      }
    }
  }
  if let Some(provider) = record.pointer("/session/pending_selection/provider").cloned() {
    record["session"]["provider"] = provider;
  }
}

fn expect_revision(if_match: Option<&str>, revision: u64) -> Result<(), ApplicationError> {
  match if_match {
    Some(value) if value != revision.to_string().as_str() => Err(
      ApplicationError::conflict("session changed; reload before saving")
        .with_code("session.changed"),
    ),
    _ => Ok(()),
  }
}
