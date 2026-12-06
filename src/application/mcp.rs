//! MCP servers for sessions: their configuration, the live connections, and what a session's shell
//! reaches them through.
//!
//! Nothing here enters the model's tool list. Every session with a shell gets a fixed section in
//! its agent instructions and a few variables in its shell's environment; the model finds the
//! servers and their tools by running `wish mcp`, and the answers arrive as ordinary command output.
//! Servers and their tools can change at any time without touching the request a conversation's
//! prompt cache is keyed on, and so can a session's MCP switch: it decides only what `wish mcp`
//! answers.
//!
//! A server runs once per session by default (`scope: "session"`), started in the session's working
//! directory the first time that session calls it. That is how servers are written to be used - one
//! client each - so it is right whether or not a server keeps state. `scope: "shared"` has every
//! session use one instance, for servers known to keep none. An instance nobody has called for
//! `idle_timeout` seconds is closed, and started again on the next call.

use crate::application::{
  config::ProxyConfig,
  error::{ApplicationError, Diagnostic},
  provider::Providers,
};
use crate::mcp::{Connection, Endpoint, McpError};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
  collections::{BTreeMap, HashMap},
  path::{Path, PathBuf},
  sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicUsize, Ordering},
  },
  time::{Duration, Instant},
};
use tokio::runtime::Handle;
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};

/// Headers a server's configuration may not set: the transport sends them itself.
const RESERVED_HEADERS: &[&str] =
  &["accept", "content-type", "mcp-session-id", "mcp-protocol-version", "last-event-id"];

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
  pub servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
  /// A local program speaking MCP on its standard input and output.
  Stdio,
  /// A remote server speaking Streamable HTTP.
  Http,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpScope {
  /// One instance per session, in the session's working directory.
  #[default]
  Session,
  /// One instance every session uses.
  Shared,
}

fn default_idle_timeout() -> u64 {
  30 * 60
}
fn default_timeout() -> u64 {
  5 * 60
}

/// One configured server.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
  #[serde(default = "crate::application::config::yes")]
  pub enabled: bool,
  pub transport: McpTransport,
  /// stdio: the program, found on `PATH` when not a path.
  #[serde(default, skip_serializing_if = "String::is_empty")]
  pub command: String,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub args: Vec<String>,
  /// stdio: variables added to the environment wish runs in.
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub env: BTreeMap<String, String>,
  /// stdio: where the program starts. Absent, a session's instance starts in the session's working
  /// directory and a shared one in the default working directory.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub cwd: Option<PathBuf>,
  /// http: the server's endpoint.
  #[serde(default, skip_serializing_if = "String::is_empty")]
  pub url: String,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub headers: BTreeMap<String, String>,
  /// http: a provider whose key is sent as `Authorization: Bearer`, for a server that comes with a
  /// subscription the provider already holds.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub auth_provider: Option<String>,
  #[serde(default = "crate::application::config::yes")]
  pub proxy_enabled: bool,
  #[serde(default)]
  pub scope: McpScope,
  /// Seconds without a call after which an instance is closed; 0 keeps it open.
  #[serde(default = "default_idle_timeout")]
  pub idle_timeout: u64,
  /// Seconds a call may go without an answer or a progress report.
  #[serde(default = "default_timeout")]
  pub timeout: u64,
}

impl McpConfig {
  pub fn validate(
    &self,
    providers: &BTreeMap<String, crate::application::provider::ProviderConfig>,
  ) -> Result<(), ApplicationError> {
    for (id, server) in &self.servers {
      if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(ApplicationError::config_field(
          "mcp.servers",
          "invalid_id",
          "MCP server names may only use letters, digits, `-` and `_`",
        ));
      }
      let invalid = |field, reason, message| {
        ApplicationError::config_field(field, reason, message)
          .with_details(json!({"field":field,"reason":reason,"server_id":id}))
      };
      if server.timeout == 0 {
        return Err(invalid(
          "mcp.timeout",
          "positive_required",
          "MCP timeout must be at least one second",
        ));
      }
      match server.transport {
        McpTransport::Stdio => {
          if server.command.trim().is_empty() {
            return Err(invalid("mcp.command", "required", "An MCP stdio server needs a command"));
          }
          if server.cwd.as_ref().is_some_and(|cwd| !cwd.is_absolute()) {
            return Err(invalid("mcp.cwd", "absolute_path", "MCP cwd must be an absolute path"));
          }
        }
        McpTransport::Http => {
          let url = reqwest::Url::parse(&server.url)
            .map_err(|_| invalid("mcp.url", "url_invalid", "MCP server URL must be valid"))?;
          if !matches!(url.scheme(), "http" | "https") {
            return Err(invalid(
              "mcp.url",
              "url_scheme",
              "MCP server URL must use http:// or https://",
            ));
          }
          for name in server.headers.keys() {
            let lower = name.to_ascii_lowercase();
            if RESERVED_HEADERS.contains(&lower.as_str()) {
              return Err(invalid("mcp.headers", "reserved_header", "The MCP transport sets this header itself")
                .with_details(json!({"field":"mcp.headers","reason":"reserved_header","server_id":id,"header_name":lower})));
            }
            if lower == "authorization" && server.auth_provider.is_some() {
              return Err(invalid("mcp.headers", "duplicate_auth", "Set either an Authorization header or auth_provider")
                .with_details(json!({"field":"mcp.headers","reason":"duplicate_auth","server_id":id,"header_name":"authorization"})));
            }
          }
          if let Some(provider) = &server.auth_provider
            && !providers.contains_key(provider)
          {
            return Err(invalid(
              "mcp.auth_provider",
              "not_found",
              "MCP auth_provider does not exist",
            ));
          }
        }
      }
    }
    Ok(())
  }
}

/// Why an MCP request could not be served.
#[derive(Debug)]
pub enum McpFailure {
  ShuttingDown,
  /// No such server or tool, or the server is switched off.
  NotFound,
  /// The server could not be started or reached.
  Connect,
  /// The server refused, or answered with something else.
  Rejected,
  /// No answer came; a call may have taken effect.
  Unknown,
}
impl From<McpError> for McpFailure {
  fn from(error: McpError) -> Self {
    match error {
      McpError::Connect(_) => Self::Connect,
      McpError::Rejected(_) => Self::Rejected,
      McpError::Unknown(_) => Self::Unknown,
    }
  }
}
impl McpFailure {
  fn public(&self) -> ApplicationError {
    use crate::application::error::ErrorKind;
    let (category, kind, code, message) = match self {
      Self::ShuttingDown => return ApplicationError::shutting_down(),
      Self::NotFound => {
        (ErrorKind::NotFound, "not_found", "mcp.not_found", "MCP server or tool not found")
      }
      Self::Connect => (
        ErrorKind::Upstream,
        "connect",
        "mcp.connect_failed",
        "Could not connect to the MCP server",
      ),
      Self::Rejected => {
        (ErrorKind::Rejected, "rejected", "mcp.rejected", "The MCP server rejected the request")
      }
      Self::Unknown => (
        ErrorKind::Timeout,
        "unknown",
        "mcp.outcome_unknown",
        "The call may still take effect; inspect state before retrying",
      ),
    };
    ApplicationError {
      code: Some(code),
      kind: category,
      message: message.into(),
      details: Some(json!({"kind": kind})),
    }
  }
}
impl From<McpFailure> for ApplicationError {
  fn from(failure: McpFailure) -> Self {
    failure.public()
  }
}

/// The session a request comes from.
pub struct Caller {
  pub session: String,
  pub cwd: PathBuf,
}

/// What the application holds about MCP apart from the connections themselves.
struct Settings {
  config: McpConfig,
  proxy: ProxyConfig,
  default_cwd: PathBuf,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct InstanceKey {
  server: String,
  /// The session an instance belongs to; `None` for a shared one.
  session: Option<String>,
}

struct Instance {
  endpoint: Endpoint,
  cwd: PathBuf,
  connection: tokio::sync::OnceCell<TrackedConnection>,
  last_used: Mutex<Instant>,
  active: AtomicUsize,
  // Also counts an instance whose handshake hasn't produced a connection yet.
  _lifetime: TaskTrackerToken,
}
impl Instance {
  fn connection(&self) -> Option<&Connection> {
    self.connection.get().map(TrackedConnection::get)
  }
}

/// Own the connection as soon as the handshake finishes, even if discovery is cancelled
/// before the connection is published. Without this, rmcp closes in the background but
/// shutdown cannot wait for it.
struct TrackedConnection {
  connection: Option<Connection>,
  lifetime: TaskTrackerToken,
  runtime: Handle,
}
impl TrackedConnection {
  fn new(connection: Connection, lifetime: TaskTrackerToken) -> Self {
    Self { connection: Some(connection), lifetime, runtime: Handle::current() }
  }
  fn get(&self) -> &Connection {
    self.connection.as_ref().unwrap()
  }
  fn start_close(&mut self) -> Option<tokio::task::JoinHandle<()>> {
    let connection = self.connection.take()?;
    Some(self.lifetime.task_tracker().spawn_on(connection.close(), &self.runtime))
  }
  async fn close(mut self) {
    if let Some(task) = self.start_close() {
      let _ = task.await;
    }
  }
}
impl Drop for TrackedConnection {
  fn drop(&mut self) {
    // Register explicit close before releasing the token, even when cancelled.
    drop(self.start_close());
  }
}

/// What is known of a server's tools, kept across its instances: the same configuration offers the
/// same tools, so listing them never needs a session's own instance.
#[derive(Clone, Default)]
struct ServerCatalog {
  tools: Option<Vec<Value>>,
  server: Value,
  error: Option<Diagnostic>,
  checked_at: Option<u64>,
}

pub struct McpHub {
  /// Tracks admitted instances, settings checks and explicit transport closes.
  closing: TaskTracker,
  settings: RwLock<Settings>,
  instances: Mutex<HashMap<InstanceKey, Arc<Instance>>>,
  catalogs: Arc<Mutex<HashMap<String, ServerCatalog>>>,
}

impl McpHub {
  pub fn new(config: McpConfig, proxy: ProxyConfig, default_cwd: PathBuf) -> Self {
    Self {
      closing: TaskTracker::new(),
      settings: RwLock::new(Settings { config, proxy, default_cwd }),
      instances: Mutex::new(HashMap::new()),
      catalogs: Arc::new(Mutex::new(HashMap::new())),
    }
  }

  fn resolve(
    &self,
    server: &McpServerConfig,
    cwd: &Path,
    providers: &Providers,
  ) -> Result<Endpoint, McpFailure> {
    let settings = self.settings.read().unwrap();
    Ok(match server.transport {
      McpTransport::Stdio => Endpoint::Stdio {
        command: server.command.clone(),
        args: server.args.clone(),
        env: server.env.clone(),
        cwd: cwd.to_owned(),
      },
      McpTransport::Http => {
        let mut headers = server.headers.clone();
        if let Some(id) = &server.auth_provider {
          let provider = providers
            .get(id)
            .filter(|provider| provider.config.enabled)
            .ok_or(McpFailure::Connect)?;
          headers
            .insert("authorization".into(), format!("Bearer {}", provider.client.get_api_key()));
        }
        Endpoint::Http {
          url: server.url.clone(),
          headers,
          proxy: settings.proxy.policy(server.proxy_enabled),
        }
      }
    })
  }

  /// The directory a server's instance starts in.
  fn start_directory(&self, server: &McpServerConfig, caller: Option<&Caller>) -> PathBuf {
    if let Some(cwd) = &server.cwd {
      return cwd.clone();
    }
    match (server.scope, caller) {
      (McpScope::Session, Some(caller)) => caller.cwd.clone(),
      _ => self.settings.read().unwrap().default_cwd.clone(),
    }
  }

  fn find_server(&self, id: &str) -> Result<McpServerConfig, McpFailure> {
    self
      .settings
      .read()
      .unwrap()
      .config
      .servers
      .get(id)
      .filter(|server| server.enabled)
      .cloned()
      .ok_or(McpFailure::NotFound)
  }

  /// Lease a current instance before releasing the registry lock, so the reaper cannot
  /// retire it between lookup and use. A closed connection is replaced.
  fn get_instance(
    &self,
    id: &str,
    caller: &Caller,
    providers: &Providers,
  ) -> Result<(Busy, Duration), McpFailure> {
    let mut instances = self.instances.lock().unwrap();
    if self.closing.is_closed() {
      return Err(McpFailure::ShuttingDown);
    }
    let server = self.find_server(id)?;
    let timeout = Duration::from_secs(server.timeout);
    let key = InstanceKey {
      server: id.to_owned(),
      session: (server.scope == McpScope::Session).then(|| caller.session.clone()),
    };
    if let Some(instance) = instances.get(&key)
      && !instance.connection().is_some_and(Connection::is_closed)
    {
      return Ok((Busy::new(instance.clone()), timeout));
    }
    let cwd = self.start_directory(&server, Some(caller));
    let endpoint = self.resolve(&server, &cwd, providers)?;
    let instance = Arc::new(Instance {
      endpoint,
      cwd,
      connection: tokio::sync::OnceCell::new(),
      last_used: Mutex::new(Instant::now()),
      active: AtomicUsize::new(0),
      _lifetime: self.closing.token(),
    });
    instances.insert(key, instance.clone());
    Ok((Busy::new(instance), timeout))
  }

  /// The instance's connection, opened on first use. Opening lists the tools into the catalog.
  async fn connect<'a>(
    &self,
    id: &str,
    instance: &'a Instance,
  ) -> Result<&'a Connection, McpFailure> {
    let catalogs = self.catalogs.clone();
    let result = instance
      .connection
      .get_or_try_init(|| async {
        let stale = {
          let (catalogs, server) = (Arc::downgrade(&catalogs), id.to_owned());
          move || {
            if let Some(catalogs) = catalogs.upgrade()
              && let Some(catalog) = catalogs.lock().unwrap().get_mut(&server)
            {
              catalog.tools = None;
            }
          }
        };
        let connection = Connection::open(&instance.endpoint, stale).await?;
        let connection = TrackedConnection::new(connection, self.closing.token());
        let tools = connection.get().list_tools().await;
        let mut catalogs = catalogs.lock().unwrap();
        let catalog = catalogs.entry(id.to_owned()).or_default();
        catalog.server = connection.get().describe_server();
        catalog.checked_at = Some(crate::utils::time::Timestamp::now().0);
        match tools {
          Ok(tools) => {
            catalog.tools = Some(tools);
            catalog.error = None;
          }
          Err(error) => catalog.error = Some(McpFailure::from(error).public().diagnostic()),
        }
        Ok::<_, McpError>(connection)
      })
      .await;
    match result {
      Ok(connection) => Ok(connection.get()),
      Err(error) => {
        let mut catalogs = self.catalogs.lock().unwrap();
        let catalog = catalogs.entry(id.to_owned()).or_default();
        let failure = McpFailure::from(error);
        catalog.error = Some(failure.public().diagnostic());
        catalog.checked_at = Some(crate::utils::time::Timestamp::now().0);
        Err(failure)
      }
    }
  }

  /// A server's tools: from the catalog, or read through the caller's instance when unknown.
  async fn get_tools(
    &self,
    id: &str,
    caller: &Caller,
    providers: &Providers,
  ) -> Result<Vec<Value>, McpFailure> {
    let cached = || self.catalogs.lock().unwrap().get(id).and_then(|c| c.tools.clone());
    if let Some(tools) = cached() {
      self.find_server(id)?;
      return Ok(tools);
    }
    let (busy, _) = self.get_instance(id, caller, providers)?;
    let connection = self.connect(id, &busy.0).await?;
    if let Some(tools) = cached() {
      return Ok(tools);
    }
    let tools = connection.list_tools().await?;
    self.catalogs.lock().unwrap().entry(id.to_owned()).or_default().tools = Some(tools.clone());
    Ok(tools)
  }

  /// Every enabled server with its tools, each summarized by the first line of its description.
  pub async fn list(
    &self,
    caller: &Caller,
    providers: &Providers,
    only: Option<&str>,
  ) -> Result<Vec<Value>, McpFailure> {
    let ids: Vec<String> = {
      let settings = self.settings.read().unwrap();
      settings
        .config
        .servers
        .iter()
        .filter(|(id, server)| server.enabled && only.is_none_or(|only| only == id.as_str()))
        .map(|(id, _)| id.clone())
        .collect()
    };
    if only.is_some() && ids.is_empty() {
      return Err(McpFailure::NotFound);
    }
    use futures_util::StreamExt;
    let listed = futures_util::stream::iter(ids.into_iter().map(|id| async move {
      match self.get_tools(&id, caller, providers).await {
        Ok(tools) => json!({"server": id, "tools": tools.iter().map(|tool| json!({
          "name": tool["name"],
          "description": tool["description"].as_str().and_then(|d| d.lines().map(str::trim).find(|l| !l.is_empty())),
        })).collect::<Vec<_>>()}),
        Err(error) => {
          let failure = error.public().diagnostic();
          json!({"server":id,"error":failure.message,"error_code":failure.code,"error_details":failure.details})
        },
      }
    })).buffered(8).collect().await;
    Ok(listed)
  }

  /// One tool's full definition.
  pub async fn describe_tool(
    &self,
    id: &str,
    tool: &str,
    caller: &Caller,
    providers: &Providers,
  ) -> Result<Value, McpFailure> {
    self
      .get_tools(id, caller, providers)
      .await?
      .into_iter()
      .find(|candidate| candidate["name"] == tool)
      .ok_or(McpFailure::NotFound)
  }

  /// Calls a tool through the caller's instance of the server.
  pub async fn call(
    &self,
    id: &str,
    tool: &str,
    arguments: Map<String, Value>,
    caller: &Caller,
    providers: &Providers,
  ) -> Result<Value, McpFailure> {
    let (busy, timeout) = self.get_instance(id, caller, providers)?;
    let connection = self.connect(id, &busy.0).await?;
    Ok(connection.call_tool(tool, arguments, timeout).await?)
  }

  /// Opens a connection of its own to a server, reads its tools into the catalog and closes it: the
  /// check behind the settings page's button.
  pub async fn check(&self, id: &str, providers: &Providers) -> Result<Value, McpFailure> {
    let server =
      self.settings.read().unwrap().config.servers.get(id).cloned().ok_or(McpFailure::NotFound)?;
    let cwd = self.start_directory(&server, None);
    let endpoint = self.resolve(&server, &cwd, providers)?;
    let lifetime = {
      let _instances = self.instances.lock().unwrap();
      if self.closing.is_closed() {
        return Err(McpFailure::ShuttingDown);
      }
      self.closing.token()
    };
    let opened = Connection::open(&endpoint, || {}).await;
    let mut catalog = ServerCatalog {
      checked_at: Some(crate::utils::time::Timestamp::now().0),
      ..Default::default()
    };
    let result = match opened {
      Ok(connection) => {
        let connection = TrackedConnection::new(connection, lifetime);
        catalog.server = connection.get().describe_server();
        let tools = connection.get().list_tools().await;
        let stderr = connection.get().get_stderr();
        connection.close().await;
        match tools {
          Ok(tools) => {
            catalog.tools = Some(tools.clone());
            Ok(json!({"server": catalog.server, "tools": tools, "stderr": stderr}))
          }
          Err(error) => {
            let failure = McpFailure::from(error);
            catalog.error = Some(failure.public().diagnostic());
            Err(failure)
          }
        }
      }
      Err(error) => {
        let failure = McpFailure::from(error);
        catalog.error = Some(failure.public().diagnostic());
        Err(failure)
      }
    };
    self.catalogs.lock().unwrap().insert(id.to_owned(), catalog);
    result
  }

  /// Every configured server, with what is known of it: for the settings page.
  pub fn describe(&self) -> Vec<Value> {
    // One lock at a time: `get_instance` takes the instances before the settings.
    let ids: Vec<String> = self.settings.read().unwrap().config.servers.keys().cloned().collect();
    let catalogs = self.catalogs.lock().unwrap().clone();
    let instances: Vec<_> = self
      .instances
      .lock()
      .unwrap()
      .iter()
      .map(|(key, instance)| (key.server.clone(), instance.clone()))
      .collect();
    ids
      .iter()
      .map(|id| {
        let catalog = catalogs.get(id).cloned().unwrap_or_default();
        let live: Vec<_> = instances
          .iter()
          .filter(|(server, instance)| {
            server == id && instance.connection().is_some_and(|c| !c.is_closed())
          })
          .map(|(_, instance)| instance.clone())
          .collect();
        let stderr = live
          .iter()
          .filter_map(|i| i.connection())
          .map(Connection::get_stderr)
          .find(|s| !s.is_empty());
        let (error, code, details) = Diagnostic::parts(catalog.error.as_ref());
        json!({
          "id": id,
          "instances": live.len(),
          "server": catalog.server,
          "tools": catalog.tools,
          "error": error,
          "error_code": code,
          "error_details": details,
          "stderr": stderr,
          "checked_at": catalog.checked_at,
        })
      })
      .collect()
  }

  /// Takes a new configuration. An instance whose server changed, went away, or would now be reached
  /// differently (another key, another proxy) is closed; the next call starts a new one.
  pub fn apply(
    &self,
    config: McpConfig,
    proxy: ProxyConfig,
    default_cwd: PathBuf,
    providers: &Providers,
  ) {
    // Publish new settings and retire old instances in the same admission order as lookup.
    let mut instances = self.instances.lock().unwrap();
    let previous = {
      let mut settings = self.settings.write().unwrap();
      let previous = std::mem::replace(&mut settings.config, config);
      settings.proxy = proxy;
      settings.default_cwd = default_cwd;
      previous
    };
    let current = self.settings.read().unwrap().config.clone();
    {
      let mut catalogs = self.catalogs.lock().unwrap();
      catalogs.retain(|id, _| {
        current.servers.get(id) == previous.servers.get(id) && current.servers.contains_key(id)
      });
    }
    instances.retain(|key, instance| {
      current.servers.get(&key.server).filter(|server| server.enabled).is_some_and(|server| {
        previous.servers.get(&key.server) == Some(server)
          && self.resolve(server, &instance.cwd, providers).is_ok_and(|e| e == instance.endpoint)
      })
    });
  }

  /// Closes instances nobody has called for their server's idle time, and ones already closed.
  pub fn reap(&self) {
    let mut instances = self.instances.lock().unwrap();
    let settings = self.settings.read().unwrap();
    instances.retain(|key, instance| {
      let closed = instance.connection().is_some_and(Connection::is_closed);
      let idle = settings.config.servers.get(&key.server).map_or(0, |s| s.idle_timeout);
      let expired = idle > 0
        && instance.active.load(Ordering::Acquire) == 0
        && instance.last_used.lock().unwrap().elapsed() >= Duration::from_secs(idle);
      !(closed || expired)
    });
  }

  /// Retires a session's own instances when it is deleted or switches MCP off.
  /// Already-admitted calls keep their leases until they finish.
  pub fn close_session(&self, session: &str) {
    self.instances.lock().unwrap().retain(|key, _| key.session.as_deref() != Some(session));
  }

  /// Stop admitting instances and wait for all leases and transport closes, including
  /// instances already removed by an earlier reap or settings change.
  pub async fn close_all(&self) {
    {
      let mut instances = self.instances.lock().unwrap();
      self.closing.close();
      instances.clear();
    }
    self.closing.wait().await;
  }
}

/// Holds a live instance through handshake, discovery, and the request that needs it.
struct Busy(Arc<Instance>);
impl Busy {
  fn new(instance: Arc<Instance>) -> Self {
    instance.active.fetch_add(1, Ordering::AcqRel);
    Self(instance)
  }
}
impl Drop for Busy {
  fn drop(&mut self) {
    let mut last_used = self.0.last_used.lock().unwrap();
    *last_used = Instant::now();
    self.0.active.fetch_sub(1, Ordering::AcqRel);
  }
}
