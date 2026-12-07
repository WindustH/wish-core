//! The application: what every handler reaches through its state - storage and the management
//! index, the configuration and what is built from it (providers, the shell, MCP servers, search
//! providers), the open sessions - and its lifecycle from startup to shutdown.
use super::accounts::{AccountRegistry, AccountRuntime};
use crate::application::{
  bridge::Bridge,
  browser_login::LoginManager,
  config::Config,
  config_file::ConfigFile,
  copilot_login::CopilotLoginManager,
  error::{ApplicationError, blocking},
  identity::read_secret,
  mcp::McpHub,
  provider::{self, Provider, Providers},
  search::{PreparedSearch, SearchHub},
  session::{Descriptor, SessionSlot},
};
use crate::storage::data_dir::DataDir;
use crate::storage::management::ManagementStore;
use crate::{
  session::Session,
  storage::{Storage, StorageOptions},
  task::ShellCommand,
};
use serde_json::{Value, json};
use std::{
  collections::BTreeMap,
  path::PathBuf,
  sync::{Arc, Mutex, RwLock},
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const SESSION_CACHE_LIMIT: usize = 128;
const SESSION_IDLE_SECONDS: u64 = 15 * 60;

pub struct App {
  pub(super) storage: Storage,
  pub(super) reclaim: Arc<tokio::sync::Notify>,
  pub(super) management: Arc<ManagementStore>,
  pub(super) config_file: AsyncMutex<ConfigFile>,
  pub browser_login: LoginManager,
  pub(super) copilot_login: CopilotLoginManager,
  /// Changes to the session list and the configuration, for `GET /events`.
  pub(super) events: tokio::sync::broadcast::Sender<Value>,
  pub(super) started: std::time::Instant,
  providers: RwLock<Providers>,
  pub(super) cooldowns: Arc<super::account_pool::CooldownTable>,
  /// The shell sessions without their own run commands under. A configuration save replaces it
  /// and hands the new one to those sessions (`SessionSlot::follow_global_shell`).
  pub(super) shell: RwLock<ShellCommand>,
  /// Serializes creation with first-input retries, including requests whose response was lost.
  pub(super) creation_lock: Arc<AsyncMutex<()>>,
  pub(super) drafts: Arc<AsyncMutex<super::draft_uploads::DraftInventory>>,
  session_open_locks: Mutex<BTreeMap<String, std::sync::Weak<AsyncMutex<()>>>>,
  /// Recently used sessions. Inactive, unreferenced slots expire after fifteen minutes;
  /// above 128 cached slots they are retired in least-recently-used order. Active work is pinned.
  pub(super) sessions: AsyncMutex<BTreeMap<String, Arc<SessionSlot>>>,
  /// A weak promotion can race cache retirement. Reuse that owner rather than opening
  /// a second state machine for the same session. Dead weak entries are pruned on reaping.
  retired_sessions: Mutex<BTreeMap<String, std::sync::Weak<SessionSlot>>>,
  pub(super) data_dir: DataDir,
  pub bearer_token: Option<String>,
  local_download_key: String,
  pub lifecycle: Lifecycle,
  pub(crate) previews: super::websites::Previews,
  /// How sessions' shells reach this server: `wish mcp` and `wish skill` go through it.
  pub bridge: Bridge,
  /// Wish's own skills: `skills` beside the configuration file.
  pub(super) skills_dir: PathBuf,
  /// MCP servers and their live connections.
  pub(super) mcp: McpHub,
  /// The search providers `web_search` asks.
  pub(super) search: SearchHub,
  pub(super) fetch: super::fetch::FetchHub,
  pub(super) images: super::image_generation::ImageHub,
  pub(super) videos: super::media_generation::MediaHub,
  pub(super) audio: super::media_generation::MediaHub,
  pub(super) asr: super::media_generation::MediaHub,
  pub(super) accounts: RwLock<AccountRegistry>,
}

/// Startup to shutdown. Shutdown begins by refusing new work and cancelling long waits, then waits
/// for every background task before storage closes.
pub struct Lifecycle {
  /// Cancelled when shutdown begins.
  pub stop: CancellationToken,
  /// Every background task: operations, schedulers, samplers, login and refresh workers.
  pub tasks: TaskTracker,
  /// Set when shutdown begins. Starting an operation holds it, so none starts after; never held
  /// across awaits.
  closing: Mutex<bool>,
}
impl Lifecycle {
  fn new() -> Self {
    Self { stop: CancellationToken::new(), tasks: TaskTracker::new(), closing: Mutex::new(false) }
  }
  pub fn require_open(&self) -> Result<(), ApplicationError> {
    if *self.closing.lock().unwrap() { Err(ApplicationError::shutting_down()) } else { Ok(()) }
  }
  /// Runs `register` unless shutdown has begun, which waits for it to finish.
  pub fn while_open<T>(&self, register: impl FnOnce() -> T) -> Option<T> {
    let closing = self.closing.lock().unwrap();
    (!*closing).then(register)
  }
  /// Awaits `future`, unless shutdown begins first.
  pub async fn until_shutdown<F: Future>(&self, future: F) -> Result<F::Output, ApplicationError> {
    tokio::select! {
      _ = self.stop.cancelled() => Err(ApplicationError::shutting_down()),
      output = future => Ok(output),
    }
  }
  fn begin_shutdown(&self) {
    *self.closing.lock().unwrap() = true;
    self.stop.cancel();
  }
}

/// A configuration, checked and built, waiting for its file to be written.
struct PreparedConfig {
  accounts: AccountRegistry,
  providers: Providers,
  search: PreparedSearch,
  fetch: super::fetch::PreparedFetch,
  images: super::image_generation::PreparedImages,
  videos: super::media_generation::PreparedMedia,
  audio: super::media_generation::PreparedMedia,
  asr: super::media_generation::PreparedMedia,
  shell: ShellCommand,
}

impl App {
  /// Existing token-authenticated read grants use the configured key. Even a tokenless
  /// server needs an unguessable short-lived read grant for media elements without headers.
  pub(crate) fn download_grant_key(&self) -> &str {
    self.bearer_token.as_deref().unwrap_or(&self.local_download_key)
  }

  pub async fn open(config: &Config, config_path: PathBuf) -> Result<Arc<Self>, ApplicationError> {
    let mut canonical = config.clone();
    canonical.migrate_accounts()?;
    let migrated = serde_json::to_value(config).map_err(ApplicationError::internal)?
      != serde_json::to_value(&canonical).map_err(ApplicationError::internal)?;
    let config = &canonical;
    config.validate()?;
    let cooldowns = Arc::default();
    let pools = super::account_pool::ExtensionPools::new(Arc::clone(&cooldowns));
    let search = SearchHub::new(&config.resolved_search()?, &config.proxy, pools.clone())?;
    let shell = config.shell.resolve(&config.proxy)?;
    let data_dir = DataDir::new(config.data_dir.clone()).map_err(ApplicationError::internal)?;
    tokio::fs::create_dir_all(data_dir.root()).await.map_err(ApplicationError::internal)?;
    let (database, management_database) = (data_dir.database(), data_dir.management_database());
    let sample_limit = config.usage.stream_sample_limit;
    let (storage, management) = blocking(move || {
      let management = ManagementStore::open(&management_database)?;
      management.set_stream_sample_limit(sample_limit);
      // A limit lowered while the server was stopped applies now.
      if let Err(error) = management.merge_stream_samples() {
        eprintln!("merging stream samples failed: {error:?}");
      }
      Ok((Storage::open(database, StorageOptions::default())?, Arc::new(management)))
    })
    .await?;
    let lifecycle = Lifecycle::new();
    let providers =
      provider::build_all(config, Arc::clone(&cooldowns), &management, &lifecycle.tasks)?;
    let skills_dir = std::path::absolute(&config_path)
      .map_err(ApplicationError::internal)?
      .with_file_name("skills");
    // Made at once, so there is a place to put skills in.
    tokio::fs::create_dir_all(&skills_dir).await.map_err(ApplicationError::internal)?;
    let accounts = config.build_accounts()?;
    let mut config_file = ConfigFile::open(config_path, config.clone())?;
    if migrated {
      config_file.write(config.clone()).await?;
    }
    let (events, _) = tokio::sync::broadcast::channel(256);
    let bearer_token = config.bearer_token_env.as_ref().map(|key| read_secret(key)).transpose()?;
    let mcp = McpHub::new(config.mcp.clone(), config.proxy.clone(), config.defaults.cwd.clone());
    let bridge = Bridge::new(&data_dir);
    let app = Arc::new(Self {
      cooldowns,
      reclaim: Default::default(),
      storage,
      management,
      config_file: AsyncMutex::new(config_file),
      browser_login: LoginManager::default(),
      copilot_login: CopilotLoginManager::default(),
      events,
      started: std::time::Instant::now(),
      providers: RwLock::new(providers),
      accounts: RwLock::new(accounts),
      shell: RwLock::new(shell),
      creation_lock: Arc::new(AsyncMutex::new(())),
      drafts: Arc::new(AsyncMutex::new(Default::default())),
      session_open_locks: Mutex::new(BTreeMap::new()),
      sessions: AsyncMutex::new(BTreeMap::new()),
      retired_sessions: Mutex::new(BTreeMap::new()),
      data_dir,
      bearer_token,
      local_download_key: format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
      ),
      previews: Default::default(),
      lifecycle,
      bridge,
      skills_dir,
      mcp,
      search,
      fetch: super::fetch::FetchHub::new(
        config.fetch.clone(),
        config.proxy.clone(),
        pools.clone(),
      )?,
      images: super::image_generation::ImageHub::new(
        &config.image_generation,
        &config.proxy,
        pools.clone(),
      )?,
      videos: super::media_generation::MediaHub::new(
        &config.video_generation,
        &config.proxy,
        pools.clone(),
      ),
      audio: super::media_generation::MediaHub::new(
        &config.audio_generation,
        &config.proxy,
        pools.clone(),
      ),
      asr: super::media_generation::MediaHub::new(
        &config.audio_transcription,
        &config.proxy,
        pools.clone(),
      ),
    });
    super::archives::recover(&app).await?;
    super::chat_run_projection::repair(&app).await?;
    crate::application::credentials::start_refresh_worker(&app);
    super::draft_uploads::start_reaper(&app);
    super::session_reclaim::start(&app);
    let reaper = app.clone();
    app.lifecycle.tasks.spawn(async move {
      let mut reclaimed_at = std::time::Instant::now();
      loop {
        tokio::select! {
          _ = reaper.lifecycle.stop.cancelled() => break,
          _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
            reaper.mcp.reap();
            if let Err(error) = super::chat_run_projection::repair(&reaper).await {
              eprintln!("chat run projection repair: {error}");
            }
            reaper.reap_sessions(reaper.started.elapsed().as_secs()).await;
            if reclaimed_at.elapsed() >= std::time::Duration::from_secs(60) {
              reclaimed_at = std::time::Instant::now();
              reaper.previews.reap().await;
              if let Err(e)=super::archives::reap_restores(&reaper).await {eprintln!("archive restore cleanup: {e}");}
              if let Err(e)=super::archives::expire(&reaper,crate::utils::time::Timestamp::now().0).await {eprintln!("export cleanup: {e}");}
              let slots: Vec<_> = reaper.sessions.lock().await.values().cloned().collect();
              futures_util::future::join_all(slots.iter().map(|slot| slot.tools.browser.reap_idle())).await;
              super::blob_preview::reap().await;
              let idle = reaper.sessions.lock().await.values().all(|slot| !slot.get_status().status.running);
              let _ = crate::utils::blocking::io(move || {
                crate::utils::model_image::reap();
                if idle { crate::utils::memory::release_unused(); }
              }).await;
            }
          },
        }
      }
    });
    Ok(app)
  }
  /// Resolve an account ID or a legacy model-service ID for sign-in and renewal.
  pub fn get_login_account(&self, id: &str) -> Result<Arc<AccountRuntime>, ApplicationError> {
    let account_id = if id.starts_with("account:") {
      id.to_owned()
    } else {
      let provider = self.get_provider(id)?;
      format!(
        "account:{}",
        provider
          .config
          .effective_credential_ids()
          .first()
          .ok_or_else(|| ApplicationError::invalid("provider has no account for sign-in"))?
      )
    };
    self.accounts.read().unwrap().get(&account_id).cloned().ok_or_else(ApplicationError::not_found)
  }
  pub fn get_service_accounts(&self) -> AccountRegistry {
    self.accounts.read().unwrap().clone()
  }
  pub fn get_provider(&self, id: &str) -> Result<Arc<Provider>, ApplicationError> {
    self
      .providers
      .read()
      .unwrap()
      .get(id)
      .filter(|p| p.config.enabled)
      .cloned()
      .ok_or_else(ApplicationError::not_found)
  }
  /// Every provider, enabled or not, as they stand now.
  pub fn get_providers(&self) -> Providers {
    self.providers.read().unwrap().clone()
  }
  /// An open session, opened from storage when it is not open yet.
  pub async fn get_session(
    self: &Arc<Self>,
    id: &str,
  ) -> Result<Arc<SessionSlot>, ApplicationError> {
    if let Some(slot) = self.sessions.lock().await.get(id) {
      slot.require_live()?;
      slot
        .last_access
        .store(self.started.elapsed().as_secs(), std::sync::atomic::Ordering::Relaxed);
      return Ok(slot.clone());
    }
    let _opening = self.lock_session_open(id).await;
    self.open_session_locked(id).await
  }

  pub(super) async fn lock_session_open(&self, id: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let opening = {
      let mut locks = self.session_open_locks.lock().unwrap();
      locks.retain(|_, lock| lock.strong_count() > 0);
      let entry = locks.entry(id.to_owned()).or_default();
      match entry.upgrade() {
        Some(lock) => lock,
        None => {
          let lock = Arc::new(AsyncMutex::new(()));
          *entry = Arc::downgrade(&lock);
          lock
        }
      }
    };
    opening.lock_owned().await
  }

  pub(super) async fn cached_session(&self, id: &str) -> Option<Arc<SessionSlot>> {
    let mut sessions = self.sessions.lock().await;
    if let Some(slot) = sessions.get(id) {
      return Some(slot.clone());
    }
    let slot = self.retired_sessions.lock().unwrap().remove(id)?.upgrade()?;
    sessions.insert(id.to_owned(), slot.clone());
    Some(slot)
  }

  pub(super) async fn open_session_locked(
    self: &Arc<Self>,
    id: &str,
  ) -> Result<Arc<SessionSlot>, ApplicationError> {
    if let Some(slot) = self.cached_session(id).await {
      slot.require_live()?;
      slot
        .last_access
        .store(self.started.elapsed().as_secs(), std::sync::atomic::Ordering::Relaxed);
      return Ok(slot);
    }
    self.lifecycle.require_open()?;
    let storage = self.storage.clone();
    let management = self.management.clone();
    let id = id.to_owned();
    let (descriptor, session) = blocking(move || {
      let value = management.read(&id)?;
      let descriptor =
        serde_json::from_value(value["session"].clone()).map_err(ApplicationError::internal)?;
      let session = Session::load(storage, &id)?;
      Ok((descriptor, session))
    })
    .await?;
    let slot = self.open_slot(descriptor, session, None).await?;
    self.sessions.lock().await.insert(slot.get_descriptor().id.clone(), slot.clone());
    Ok(slot)
  }
  /// Only releases cache ownership. Persisted history, blobs and task captures stay intact.
  pub(super) async fn reap_sessions(&self, now: u64) {
    use std::sync::atomic::Ordering;
    let mut sessions = self.sessions.lock().await;
    let mut retired = self.retired_sessions.lock().unwrap();
    retired.retain(|_, slot| slot.strong_count() > 0);
    let mut candidates: Vec<_> = sessions
      .iter()
      .filter(|(_, slot)| Arc::strong_count(slot) == 1 && slot.can_unload())
      .map(|(id, slot)| (slot.last_access.load(Ordering::Relaxed), id.clone()))
      .collect();
    candidates.sort_unstable();
    for (last_access, id) in candidates {
      if sessions.len() <= SESSION_CACHE_LIMIT
        && now.saturating_sub(last_access) < SESSION_IDLE_SECONDS
      {
        break;
      }
      if let Some(slot) = sessions.remove(&id) {
        retired.insert(id, Arc::downgrade(&slot));
        // Drop under cache admission: a new opener cannot race the old Session's owner release.
        drop(slot);
      }
    }
    retired.retain(|_, slot| slot.strong_count() > 0);
  }
  /// Opens a slot for a session and installs the tools its switches give it, then saves its index
  /// record.
  pub(super) async fn open_slot(
    self: &Arc<Self>,
    descriptor: Descriptor,
    session: Session,
    initial_folder: Option<&str>,
  ) -> Result<Arc<SessionSlot>, ApplicationError> {
    let mut descriptor = descriptor;
    let recovered = descriptor.restore_settings_commit(session.settings_commit());
    let slot = SessionSlot::open(self, descriptor, session).await?;
    {
      let mut session = slot.session.lock().await;
      if session.get_state().is_stable() {
        let current = session.get_config().clone();
        let config = slot.configure_tools(current.clone())?;
        crate::application::instructions::persist_agent_instructions(
          &mut session,
          config,
          slot.get_descriptor().tools,
        )?;
        slot.refresh_status(&session);
      }
    }
    if let Err(error) = slot.persist_index_in(initial_folder) {
      if !recovered || initial_folder.is_some() {
        return Err(error);
      }
      // Even if the catalog is still not writable after a restart, the detail and mutation
      // paths on this owner must honor the durable revision and descriptor from the engine.
      eprintln!("replaying committed session settings: {error}");
    }
    Ok(slot)
  }

  /// Saves the configuration a settings page sends, named at the revision it read, and puts it in
  /// place. Nothing is written or changed unless all of it checks out.
  pub async fn save_config(
    &self,
    revision: String,
    value: Value,
  ) -> Result<Value, ApplicationError> {
    let mut file = self.config_file.lock().await;
    let next = file.read_save(&revision, value).await?;
    let prepared = self.prepare_config(&next, &file.config)?;
    file.write(next).await?;
    self.apply_config(prepared, &file.config).await;
    let _ = self.events.send(json!({"type":"configuration_changed"}));
    file.redacted()
  }

  /// A renewal changes account material, not service topology. Reuse transports, caches
  /// and shared credential cells; only authenticated MCP endpoints may need reconnecting.
  pub(super) async fn save_renewed_credentials(
    &self,
    revision: String,
    next: Config,
    id: &str,
    credentials: &crate::protocol::endpoint::Credentials,
  ) -> Result<(), ApplicationError> {
    self.lifecycle.require_open()?;
    let mut file = self.config_file.lock().await;
    file.check_revision(&revision).await?;
    let config = next.accounts.get(id).ok_or_else(ApplicationError::not_found)?;
    let account_key = format!("account:{id}");
    let mut account = self
      .accounts
      .read()
      .unwrap()
      .get(&account_key)
      .map(|account| account.as_ref().clone())
      .ok_or_else(ApplicationError::not_found)?;
    let mut renewed = account.client.get_credentials().clone();
    renewed.api_key = credentials.api_key.clone();
    renewed.refresh_token = config.refresh_token.clone();
    renewed.expires_at = config.expires_at;
    if credentials.account_id.is_some() {
      renewed.account_id = credentials.account_id.clone();
    }
    if credentials.project.is_some() {
      renewed.project = credentials.project.clone();
    }
    account.config = config.clone();
    account.client = account.client.with_credentials(renewed.clone());
    let mut providers = self.providers.read().unwrap().clone();
    for provider in providers.values_mut().filter(|provider| provider.config.uses_account(id)) {
      let provider = Arc::make_mut(provider);
      provider.renew_account(id, config, &renewed);
    }
    // Search adapters with an embedded account key are the only service definitions
    // that need rebuilding; media/fetch runners receive the account registry per call.
    let search = next
      .search
      .providers
      .values()
      .any(|provider| provider.credential_id.as_deref() == Some(id))
      .then(|| SearchHub::prepare(&next.resolved_search()?, &next.proxy))
      .transpose()?;
    file.write(next).await?;
    for provider in providers.values().filter(|provider| provider.config.uses_account(id)) {
      if let Some(slot) = provider.accounts.iter().find(|s| s.account_id == id) {
        *slot.credentials.write().unwrap() = renewed.clone();
      }
    }
    *account.current.write().unwrap() = false;
    account.current = Arc::new(RwLock::new(true));
    self.cooldowns.clear_global(id);
    self.accounts.write().unwrap().insert(account_key, Arc::new(account));
    if let Some(search) = search {
      self.search.apply(search);
    }
    self.mcp.apply(
      file.config.mcp.clone(),
      file.config.proxy.clone(),
      file.config.defaults.cwd.clone(),
      &providers,
    );
    *self.providers.write().unwrap() = providers;
    let _ = self.events.send(json!({"type":"configuration_changed"}));
    Ok(())
  }
  /// Checks a configuration a save sends against the current one, and builds what it describes.
  fn prepare_config(
    &self,
    next: &Config,
    current: &Config,
  ) -> Result<PreparedConfig, ApplicationError> {
    next.validate()?;
    let search = SearchHub::prepare(&next.resolved_search()?, &next.proxy)?;
    let fetch = super::fetch::FetchHub::prepare(&next.fetch, &next.proxy)?;
    let images = super::image_generation::ImageHub::prepare(&next.image_generation, &next.proxy)?;
    let videos = super::media_generation::MediaHub::prepare(&next.video_generation, &next.proxy);
    let audio = super::media_generation::MediaHub::prepare(&next.audio_generation, &next.proxy);
    let asr = super::media_generation::MediaHub::prepare(&next.audio_transcription, &next.proxy);
    let shell = next.shell.resolve(&next.proxy)?;
    if next.listen != current.listen
      || next.ssh != current.ssh
      || next.data_dir != current.data_dir
      || next.bearer_token_env != current.bearer_token_env
      || next.web_dir != current.web_dir
      || next.allowed_hosts != current.allowed_hosts
    {
      return Err(ApplicationError::invalid(
        "listen, ssh, data_dir, bearer_token_env, web_dir and allowed_hosts are startup settings; edit \
         the file and restart",
      ).with_code("config.restart_required"));
    }
    let providers =
      provider::build_all(next, self.cooldowns.clone(), &self.management, &self.lifecycle.tasks)?;
    if !next.defaults.provider.is_empty() && !providers.contains_key(&next.defaults.provider) {
      return Err(ApplicationError::config_field(
        "defaults.provider",
        "not_found",
        "default provider does not exist",
      ));
    }
    if !next.defaults.cwd.is_absolute() {
      return Err(ApplicationError::config_field(
        "defaults.cwd",
        "absolute_path",
        "default cwd must be absolute",
      ));
    }
    // Validate core budgets without creating a persistent session.
    let _ = Session::new(next.defaults.session_config())?;
    let accounts = next.build_accounts()?;
    Ok(PreparedConfig { accounts, providers, search, fetch, images, videos, audio, asr, shell })
  }
  async fn apply_config(&self, prepared: PreparedConfig, config: &Config) {
    let PreparedConfig {
      accounts,
      mut providers,
      search,
      fetch,
      images,
      videos,
      audio,
      asr,
      shell,
    } = prepared;
    {
      let previous = self.providers.read().unwrap();
      for (id, provider) in &mut providers {
        if let Some(old) = previous.get(id) {
          Arc::make_mut(provider).inherit_credentials(old);
        }
      }
    }
    self.mcp.apply(
      config.mcp.clone(),
      config.proxy.clone(),
      config.defaults.cwd.clone(),
      &providers,
    );
    self.search.apply(search);
    self.fetch.apply(fetch);
    self.images.apply(images);
    self.videos.apply(videos);
    self.audio.apply(audio);
    self.asr.apply(asr);
    self.management.set_stream_sample_limit(config.usage.stream_sample_limit);
    let management = self.management.clone();
    self.lifecycle.while_open(|| {
      self.lifecycle.tasks.spawn(async move {
        let result = crate::utils::blocking::io(move || management.merge_stream_samples()).await;
        if !matches!(result, Ok(Ok(_))) {
          eprintln!("merging stream samples failed: {result:?}");
        }
      })
    });
    {
      let mut registry = self.accounts.write().unwrap();
      for (key, old) in registry.iter() {
        *old.current.write().unwrap() = false;
        if accounts
          .get(key)
          .is_none_or(|new| new.client.get_credentials() != old.client.get_credentials())
          && let Some(id) = key.strip_prefix("account:")
        {
          self.cooldowns.clear_global(id);
        }
      }
      *registry = accounts;
    }
    *self.providers.write().unwrap() = providers;
    *self.shell.write().unwrap() = shell.clone();
    for slot in self.sessions.lock().await.values() {
      slot.follow_global_shell(&shell, &config.proxy);
    }
  }

  pub async fn begin_shutdown(&self) {
    self.lifecycle.begin_shutdown();
    for slot in self.sessions.lock().await.values() {
      slot.interrupt();
    }
  }
  pub async fn finish_shutdown(&self) -> Result<(), ApplicationError> {
    let slots: Vec<_> = self.sessions.lock().await.values().cloned().collect();
    futures_util::future::join_all(slots.iter().map(|slot| slot.tools.browser.set_enabled(false)))
      .await;
    self.lifecycle.tasks.close();
    self.lifecycle.tasks.wait().await;
    self.mcp.close_all().await;
    // A supervisor can report an unknown task outcome even after stopping its other
    // processes. Still stop the other sessions and explicitly checkpoint/close storage.
    let mut shell_error = None;
    for slot in slots {
      if let Some(shell) = slot.tools.tasks()
        && let Err(error) = shell.shutdown().await
      {
        if shell_error.is_none() {
          shell_error = Some(ApplicationError::internal(error));
        } else {
          eprintln!("shutting down shell for {}: {error}", slot.get_descriptor().id);
        }
      }
    }
    let storage = self.storage.clone();
    let storage_result = blocking(move || {
      storage.shutdown()?;
      Ok(())
    })
    .await;
    if let Some(error) = shell_error {
      if let Err(storage_error) = storage_result {
        eprintln!("shutting down storage: {storage_error}");
      }
      return Err(error);
    }
    storage_result
  }
}
