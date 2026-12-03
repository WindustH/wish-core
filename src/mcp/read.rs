//! A bounded, single-use Streamable HTTP exchange for fixed, read-only extension endpoints.
//! No generic MCP registry, redirects, reconnects, or automatic call resubmissions.
use crate::{
  protocol::{
    attempt::parse_retry_after,
    error::{
      Error, TransportFailure,
      mcp_read::{Diagnostic, Reason, Stage, http_message},
    },
  },
  transport::{Proxy, apply_proxy, pooled_client_builder},
};
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) const MAX_WIRE: usize = 8 * 1024 * 1024;
const SESSION: &str = "mcp-session-id";
const VERSION: &str = "mcp-protocol-version";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);

#[derive(Clone)]
pub(crate) struct Client {
  http: reqwest::Client,
  timeout: Duration,
}

/// Exact tool names and version rules for a fixed read endpoint, chosen by its adapter.
pub(crate) struct Tool {
  pub(crate) names: &'static [&'static str],
  pub(crate) allow_2024_11_05: bool,
}

fn malformed(stage: Stage, reason: Reason) -> Error {
  Error::McpRead(Diagnostic::new(stage, reason))
}
fn network(message: &str) -> Error {
  Error::Transport(TransportFailure { retryable: false, message: message.into() })
}
fn timeout() -> Error {
  network("Coding Plan MCP request timed out; no call was retried")
}

/// Errors may contain credentials, query text or arbitrary provider prose. Only normalized
/// classes leave this layer, for rate-limit/auth handling. Never retain the upstream message.
pub(crate) fn refused(value: &Value, before_call: bool) -> Error {
  fn classify(v: &Value) -> Option<(&'static str, &'static str)> {
    match v.as_str() {
      Some(
        "RESOURCE_EXHAUSTED" | "insufficient_quota" | "quota_exhausted" | "usage_limit_reached",
      ) => Some(("quota_exhausted", "Coding Plan MCP quota exhausted")),
      Some("UNAUTHENTICATED") => Some(("UNAUTHENTICATED", "Coding Plan MCP key was refused")),
      Some("PERMISSION_DENIED") => Some(("PERMISSION_DENIED", "Coding Plan MCP access was denied")),
      Some("rate_limit_exceeded") => {
        Some(("rate_limit_exceeded", "Coding Plan MCP usage is limited"))
      }
      _ => match v.as_u64() {
        Some(401) => Some(("UNAUTHENTICATED", "Coding Plan MCP key was refused")),
        Some(403) => Some(("PERMISSION_DENIED", "Coding Plan MCP access was denied")),
        Some(429) => Some(("rate_limit_exceeded", "Coding Plan MCP usage is limited")),
        _ => None,
      },
    }
  }
  let known = classify(&value["code"]).or_else(|| classify(&value["data"]["code"]));
  let (code, message) = known.map_or((None, "Coding Plan MCP refused the request"), |(c, m)| {
    (before_call.then(|| c.into()), m)
  });
  Error::from_in_band(code, message.into())
}

struct Exchange<'a> {
  http: &'a reqwest::Client,
  endpoint: &'a str,
  authorization: HeaderValue,
  session: Option<HeaderValue>,
  version: Option<&'static str>,
}
impl Client {
  pub(crate) fn new(proxy: Proxy) -> Result<Self, Error> {
    let http = apply_proxy(
      pooled_client_builder()
        .connect_timeout(Duration::from_secs(5))
        .https_only(!cfg!(feature = "mcp-read-test-fixtures"))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never()),
      proxy,
    )?
    .build()
    .map_err(|_| Error::Build("could not create Coding Plan MCP client".into()))?;
    let timeout = DEFAULT_TIMEOUT;
    #[cfg(feature = "mcp-read-test-fixtures")]
    let timeout = std::env::var("WISH_TEST_MCP_READ_TIMEOUT_MS")
      .ok()
      .and_then(|v| v.parse::<u64>().ok())
      .filter(|n| (50..=5000).contains(n))
      .map_or(timeout, Duration::from_millis);
    Ok(Self { http, timeout })
  }

  pub(crate) async fn call(
    &self,
    endpoint: &'static str,
    key: &str,
    tool: Tool,
    arguments: impl FnOnce(&Value) -> Result<Value, Error>,
  ) -> Result<Value, Error> {
    let mut authorization = HeaderValue::from_str(&format!("Bearer {key}"))
      .map_err(|_| Error::Build("invalid Coding Plan account key".into()))?;
    authorization.set_sensitive(true);
    #[cfg(feature = "mcp-read-test-fixtures")]
    let fixture = fixture_endpoint(endpoint)?;
    #[cfg(feature = "mcp-read-test-fixtures")]
    let endpoint = &fixture;
    let mut exchange =
      Exchange { http: &self.http, endpoint, authorization, session: None, version: None };
    tokio::time::timeout(self.timeout, exchange.run(tool, arguments))
      .await
      .map_err(|_| timeout())?
  }
}
impl Exchange<'_> {
  async fn run(
    &mut self,
    tool: Tool,
    arguments: impl FnOnce(&Value) -> Result<Value, Error>,
  ) -> Result<Value, Error> {
    let init = self
      .post(
        Some(1),
        Stage::Initialize,
        json!({
          "protocolVersion":"2025-03-26","capabilities":{},
          "clientInfo":{"name":"wish","version":env!("CARGO_PKG_VERSION")},
        }),
      )
      .await?;
    self.version = Some(match init["protocolVersion"].as_str() {
      Some("2024-11-05") if tool.allow_2024_11_05 => "2024-11-05",
      Some("2025-03-26") => "2025-03-26",
      Some("2025-06-18") => "2025-06-18",
      Some("2025-11-25") => "2025-11-25",
      _ => return Err(malformed(Stage::Initialize, Reason::ProtocolVersion)),
    });
    if !init["capabilities"]["tools"].is_object() {
      return Err(malformed(Stage::Initialize, Reason::ToolsCapability));
    }
    self.post(None, Stage::InitializedNotification, Value::Null).await?;
    let mut cursor = None::<String>;
    let mut selected = None;
    for id in 2..=5 {
      let params = cursor.as_ref().map_or_else(|| json!({}), |c| json!({"cursor":c}));
      let list = self.post(Some(id), Stage::ToolsList, params).await?;
      for entry in
        list["tools"].as_array().ok_or_else(|| malformed(Stage::ToolsList, Reason::ListShape))?
      {
        if let Some(name) = tool.names.iter().copied().find(|&name| entry["name"] == name) {
          if selected.is_some() {
            return Err(malformed(Stage::ToolsList, Reason::ToolDuplicate));
          }
          selected = Some((
            name,
            entry["inputSchema"].clone(),
            entry.get("outputSchema").is_none_or(|s| s["type"] == "object"),
          ));
        }
      }
      match list.get("nextCursor") {
        None | Some(Value::Null) => break,
        Some(Value::String(next))
          if id < 5 && !next.is_empty() && next.len() <= 1024 && cursor.as_ref() != Some(next) =>
        {
          cursor = Some(next.clone())
        }
        _ => return Err(malformed(Stage::ToolsList, Reason::ListCursor)),
      }
    }
    let (name, schema, output_ok) =
      selected.ok_or_else(|| malformed(Stage::ToolsList, Reason::ToolNotFound))?;
    if !output_ok {
      return Err(malformed(Stage::ToolsList, Reason::OutputSchema));
    }
    let args = arguments(&schema)?;
    self.post(Some(6), Stage::ToolsCall, json!({"name":name,"arguments":args})).await
  }

  async fn post(&mut self, id: Option<u64>, stage: Stage, params: Value) -> Result<Value, Error> {
    let method = match stage {
      Stage::Initialize => "initialize",
      Stage::InitializedNotification => "notifications/initialized",
      Stage::ToolsList => "tools/list",
      Stage::ToolsCall => "tools/call",
      Stage::ResultDecode | Stage::ResultValidate => unreachable!("not an MCP request stage"),
    };
    let bad = |reason| malformed(stage, reason);
    let mut message = json!({"jsonrpc":"2.0","method":method});
    if let Some(id) = id {
      message["id"] = json!(id);
    }
    if !params.is_null() {
      message["params"] = params;
    }
    let mut request = self
      .http
      .post(self.endpoint)
      .header(AUTHORIZATION, self.authorization.clone())
      .header(ACCEPT, "application/json, text/event-stream")
      .header(CONTENT_TYPE, "application/json")
      .body(message.to_string());
    if let Some(session) = &self.session {
      request = request.header(SESSION, session.clone());
    }
    if let Some(version) = self.version {
      request = request.header(VERSION, version);
    }
    let response = request.send().await.map_err(|e| {
      if e.is_timeout() {
        timeout()
      } else {
        network("Coding Plan MCP connection failed; no call was retried")
      }
    })?;
    let status = response.status();
    if !status.is_success() {
      let retry_after = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after);
      let status = status.as_u16();
      if stage == Stage::ToolsCall {
        return Err(Error::McpCallHttp { status, retry_after_ms: retry_after });
      }
      return Err(
        Error::from_http(status, None, http_message(status).into()).with_retry_after(retry_after),
      );
    }
    if let Some(session) = response.headers().get(SESSION) {
      if session.is_empty()
        || session.len() > 1024
        || self.session.as_ref().is_some_and(|id| id != session)
      {
        return Err(bad(Reason::SessionMetadata));
      }
      if stage == Stage::Initialize {
        let mut session = session.clone();
        session.set_sensitive(true);
        self.session = Some(session);
      }
    }
    let Some(id) = id else {
      return Ok(Value::Null);
    };
    let media = response
      .headers()
      .get(CONTENT_TYPE)
      .and_then(|h| h.to_str().ok())
      .unwrap_or_default()
      .split(';')
      .next()
      .unwrap_or_default()
      .trim();
    if media.eq_ignore_ascii_case("text/event-stream") {
      let mut seen = 0usize;
      let chunks = response.bytes_stream().map(move |chunk| {
        let chunk = chunk.map_err(std::io::Error::other)?;
        seen = seen.saturating_add(chunk.len());
        if seen > MAX_WIRE {
          return Err(std::io::Error::from(std::io::ErrorKind::FileTooLarge));
        }
        Ok(chunk)
      });
      let mut events = sse_stream::SseStream::from_bytes_stream(chunks);
      while let Some(event) = events.next().await {
        let event = event.map_err(|error| match error {
          sse_stream::Error::Body(ref inner)
            if inner
              .downcast_ref::<std::io::Error>()
              .is_some_and(|e| e.kind() == std::io::ErrorKind::FileTooLarge) =>
          {
            bad(Reason::BodyTooLarge)
          }
          _ => bad(Reason::SseFrame),
        })?;
        // The fixed POST endpoint never follows the legacy GET/SSE endpoint announcement.
        if event.event.as_deref() == Some("endpoint") {
          return Err(bad(Reason::SseFrame));
        }
        let Some(data) = event.data else { continue };
        if data.trim().is_empty() {
          continue;
        }
        if let Some(result) =
          rpc(serde_json::from_str(&data).map_err(|_| bad(Reason::Json))?, id, stage)?
        {
          return Ok(result);
        }
      }
      return Err(bad(Reason::SseMissingReply));
    }
    if !media.eq_ignore_ascii_case("application/json") {
      return Err(bad(Reason::MediaType));
    }
    let mut body = Vec::new();
    let mut chunks = response.bytes_stream();
    while let Some(chunk) = chunks.next().await {
      let chunk = chunk
        .map_err(|_| network("Coding Plan MCP response was interrupted; no call was retried"))?;
      if body.len().saturating_add(chunk.len()) > MAX_WIRE {
        return Err(bad(Reason::BodyTooLarge));
      }
      body.extend(chunk);
    }
    rpc(serde_json::from_slice(&body).map_err(|_| bad(Reason::Json))?, id, stage)?
      .ok_or_else(|| bad(Reason::RpcEnvelope))
  }
}
fn rpc(mut value: Value, id: u64, stage: Stage) -> Result<Option<Value>, Error> {
  if value["jsonrpc"] != "2.0" {
    return Err(malformed(stage, Reason::RpcVersion));
  }
  if value.get("id").is_none() && value["method"].is_string() {
    return Ok(None);
  }
  if value["id"].as_u64() != Some(id) {
    return Err(malformed(stage, Reason::RpcId));
  }
  match (value.get("result").is_some(), value.get("error")) {
    (true, None) => Ok(Some(value["result"].take())),
    (false, Some(error)) => Err(refused(error, stage != Stage::ToolsCall)),
    _ => Err(malformed(stage, Reason::RpcEnvelope)),
  }
}

// Compiled out entirely in production. Even in this test build only raw loopback IPs are allowed.
#[cfg(feature = "mcp-read-test-fixtures")]
fn fixture_endpoint(endpoint: &str) -> Result<String, Error> {
  let bad = || Error::Build("invalid MCP test endpoint".into());
  let production = reqwest::Url::parse(endpoint).map_err(|_| bad())?;
  const CN: &str = "WISH_TEST_MCP_READ_CN_LOOPBACK";
  const GLOBAL: &str = "WISH_TEST_MCP_READ_GLOBAL_LOOPBACK";
  let (env, peer) = match production.host_str() {
    Some("open.bigmodel.cn") => (CN, GLOBAL),
    Some("api.z.ai") => (GLOBAL, CN),
    _ => return Err(bad()),
  };
  let origin = std::env::var(env)
    .map_err(|_| Error::Build("regional MCP test origin is required in fixture builds".into()))?;
  let mut origin = reqwest::Url::parse(&origin).map_err(|_| bad())?;
  if origin.scheme() != "http"
    || origin.host_str() != Some("127.0.0.1")
    || origin.port().is_none()
    || !origin.username().is_empty()
    || origin.password().is_some()
    || origin.query().is_some()
    || origin.fragment().is_some()
    || origin.path() != "/"
  {
    return Err(Error::Build("MCP test endpoint must be a loopback origin".into()));
  }
  if std::env::var(peer)
    .ok()
    .and_then(|v| reqwest::Url::parse(&v).ok())
    .is_some_and(|peer| peer.origin() == origin.origin())
  {
    return Err(Error::Build(
      "regional MCP test endpoints must use different loopback origins".into(),
    ));
  }
  origin.set_path(production.path());
  Ok(origin.to_string())
}
