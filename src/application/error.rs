//! Application failures independent of the HTTP adapter, and blocking persistence execution.
use crate::{session::SessionError, storage::StorageError};
use serde_json::json;

pub const SESSION_ARCHIVING: &str = "session.archiving";
pub(super) const SESSION_PROVIDER_UNAVAILABLE: &str = "session.provider_unavailable";
pub const BROWSER_CLIENT_ALREADY_CONNECTED: &str = "browser.client_already_connected";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
  InvalidInput,
  TooLarge,
  Conflict,
  NotFound,
  Unauthorized,
  Forbidden,
  Internal,
  Unsupported,
  Upstream,
  Rejected,
  Timeout,
}
impl ErrorKind {
  fn code(self) -> &'static str {
    match self {
      Self::InvalidInput => "request.invalid",
      Self::TooLarge => "request.too_large",
      Self::Conflict => "request.conflict",
      Self::NotFound => "request.not_found",
      Self::Unauthorized => "auth.unauthorized",
      Self::Forbidden => "auth.forbidden",
      Self::Internal => "server.internal",
      Self::Unsupported => "request.unsupported",
      Self::Upstream => "upstream.failed",
      Self::Rejected => "request.rejected",
      Self::Timeout => "upstream.timeout",
    }
  }
  pub fn http_status(self) -> u16 {
    match self {
      Self::InvalidInput => 400,
      Self::TooLarge => 413,
      Self::Conflict => 409,
      Self::NotFound => 404,
      Self::Unauthorized => 401,
      Self::Forbidden => 403,
      Self::Internal => 500,
      Self::Unsupported => 501,
      Self::Upstream => 502,
      Self::Rejected => 422,
      Self::Timeout => 504,
    }
  }
}
#[derive(Debug)]
pub struct ApplicationError {
  pub kind: ErrorKind,
  pub(crate) code: Option<&'static str>,
  pub message: String,
  pub details: Option<serde_json::Value>,
}
impl ApplicationError {
  /// Set at the typed failure source; diagnostic wording never determines the code.
  pub fn with_code(mut self, code: &'static str) -> Self {
    self.code = Some(code);
    self
  }
  pub(crate) fn with_kind(mut self, kind: ErrorKind) -> Self {
    self.kind = kind;
    self
  }
  pub fn code(&self) -> &'static str {
    self.code.unwrap_or_else(|| self.kind.code())
  }
  pub fn with_details(mut self, details: serde_json::Value) -> Self {
    self.details = Some(details);
    self
  }
  pub fn with_message(mut self, message: impl Into<String>) -> Self {
    self.message = message.into();
    self
  }
  /// Do not serialize an internal exception or an untrusted upstream body. The
  /// original diagnostic is still available for internal callers and logging.
  pub fn public_message(&self) -> &str {
    match (self.kind, self.code()) {
      (ErrorKind::Internal, "operation.outcome_unknown") => {
        "The operation may have taken effect. Inspect the state before retrying."
      }
      (ErrorKind::Internal, "terminal.input_writer_closed") => {
        "Terminal input writer closed; do not repeat input automatically"
      }
      (ErrorKind::Internal, "terminal.failure") => "The terminal could not complete the operation",
      (ErrorKind::Internal, "archive.export_too_large") => "Export exceeds 4 GiB",
      (ErrorKind::Internal, _) => "Internal server error",
      (_, "upstream.request_invalid") => "The request does not match the upstream protocol",
      (
        _,
        "mcp.connect_failed"
        | "account.pool_cooling_down"
        | "search.searxng_forbidden"
        | "login.enrollment_failed",
      ) => &self.message,
      (ErrorKind::Upstream, _) => "The upstream service could not complete the request",
      _ => &self.message,
    }
  }
  pub(crate) fn config_field(field: &'static str, reason: &'static str, message: &str) -> Self {
    Self::invalid(message)
      .with_code("config.invalid_field")
      .with_details(json!({"field": field, "reason": reason}))
  }
  pub(crate) fn config_document() -> Self {
    Self::invalid("Invalid configuration document").with_code("config.invalid_document")
  }
  pub(crate) fn config_secret(field: &str, message: &str) -> Self {
    Self::invalid(message).with_code("config.secret_missing").with_details(json!({"field": field}))
  }
  pub(crate) fn diagnostic(&self) -> Diagnostic {
    Diagnostic {
      code: self.code(),
      message: self.public_message().to_owned(),
      details: self.details.clone(),
    }
  }
  pub fn batch_failure(&self, id: String) -> serde_json::Value {
    json!({"id":id,"status":self.kind.http_status(),"code":self.code(),
      "error":self.public_message(),"details":self.details})
  }
  pub fn invalid(message: impl Into<String>) -> Self {
    Self { code: None, kind: ErrorKind::InvalidInput, message: message.into(), details: None }
  }
  pub fn conflict(message: impl Into<String>) -> Self {
    Self { code: None, kind: ErrorKind::Conflict, message: message.into(), details: None }
  }
  pub(super) fn shell_disabled() -> Self {
    Self::conflict("shell is disabled for this session").with_code("shell.disabled")
  }
  pub(super) fn shell_start_failed() -> Self {
    Self::invalid("Could not initialize the session shell").with_code("shell.start_failed")
  }
  pub(super) fn tree_changed() -> Self {
    crate::storage::repository_error::RepositoryError::SessionTreeChanged.into()
  }
  pub(super) fn not_settled() -> Self {
    Self::conflict("session did not settle; try again").with_code("session.not_settled")
  }
  pub(super) fn folder_changed() -> Self {
    crate::storage::repository_error::RepositoryError::FolderContentsChanged.into()
  }
  pub(crate) fn browser_client_already_connected() -> Self {
    Self::conflict("a client browser is already connected")
      .with_code(BROWSER_CLIENT_ALREADY_CONNECTED)
  }
  pub fn not_found() -> Self {
    Self { code: None, kind: ErrorKind::NotFound, message: "not found".into(), details: None }
  }
  pub fn unauthorized() -> Self {
    Self {
      code: None,
      kind: ErrorKind::Unauthorized,
      message: "unauthorized".into(),
      details: None,
    }
  }
  pub fn internal(error: impl std::fmt::Display) -> Self {
    Self { code: None, kind: ErrorKind::Internal, message: error.to_string(), details: None }
  }
  /// An external operation may have taken effect; callers must inspect state before retrying.
  pub fn unknown(message: impl Into<String>) -> Self {
    Self {
      kind: ErrorKind::Internal,
      code: Some("operation.outcome_unknown"),
      message: message.into(),
      details: Some(json!({"kind":"unknown"})),
    }
  }
  /// Shutdown has begun: nothing new starts, and waits in progress end.
  pub fn shutting_down() -> Self {
    Self::conflict("server is shutting down").with_code("server.shutting_down")
  }
}
/// A public failure for envelopes that are not an HTTP problem response (polls, WS and SSE).
#[derive(Clone, Debug)]
pub(crate) struct Diagnostic {
  pub code: &'static str,
  pub message: String,
  pub details: Option<serde_json::Value>,
}
impl Diagnostic {
  pub(crate) fn new(code: &'static str, message: &str) -> Self {
    Self { code, message: message.into(), details: None }
  }
  pub(crate) fn parts(
    value: Option<&Self>,
  ) -> (Option<&str>, Option<&str>, Option<&serde_json::Value>) {
    (
      value.map(|e| e.message.as_str()),
      value.map(|e| e.code),
      value.and_then(|e| e.details.as_ref()),
    )
  }
}
impl std::fmt::Display for ApplicationError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "{}", self.message)
  }
}
impl std::error::Error for ApplicationError {}
impl From<SessionError> for ApplicationError {
  fn from(error: SessionError) -> Self {
    match error {
      SessionError::Storage(e) => e.into(),
      SessionError::InvalidRunBudget(_) => {
        Self::invalid(error.to_string()).with_code("config.run_budget_invalid")
      }
      SessionError::InvalidCompaction(_) => {
        Self::invalid(error.to_string()).with_code("config.compaction_invalid")
      }
      SessionError::Busy
      | SessionError::UnexpectedPhase
      | SessionError::Suspended
      | SessionError::InputRequestConflict => Self::conflict(error.to_string()),
      _ => Self::invalid(error.to_string()),
    }
  }
}
impl From<StorageError> for ApplicationError {
  fn from(error: StorageError) -> Self {
    match error {
      StorageError::NotFound(_) => Self::not_found(),
      StorageError::AlreadyExists(_) | StorageError::AlreadyOpen(_) => {
        Self::conflict(error.to_string())
      }
      StorageError::InvalidRange => Self::invalid(error.to_string()),
      _ => Self::internal(error),
    }
  }
}
impl From<rusqlite::Error> for ApplicationError {
  fn from(error: rusqlite::Error) -> Self {
    Self::internal(error)
  }
}
impl From<crate::tool::ask_user::AnswerError> for ApplicationError {
  fn from(error: crate::tool::ask_user::AnswerError) -> Self {
    use crate::tool::ask_user::AnswerError;
    match error {
      AnswerError::NotFound => Self::not_found(),
      AnswerError::Invalid(_) => {
        Self::invalid(error.to_string()).with_code("question.invalid_answer")
      }
      AnswerError::Indexed { index, .. } => Self::invalid(error.to_string())
        .with_code("question.invalid_answer")
        .with_details(json!({"index":index})),
      AnswerError::Empty => Self::invalid(error.to_string()).with_code("question.empty_answer"),
      AnswerError::Closed => Self::conflict(error.to_string()).with_code("question.closed"),
      AnswerError::AlreadyAnswered => {
        Self::conflict(error.to_string()).with_code("question.already_answered")
      }
    }
  }
}
impl From<crate::protocol::error::Error> for ApplicationError {
  fn from(error: crate::protocol::error::Error) -> Self {
    use crate::protocol::error::Error;
    let (kind, code, details) = match &error {
      Error::Build(_) => (ErrorKind::InvalidInput, "upstream.request_invalid", None),
      Error::Unsupported { feature, .. } => (
        ErrorKind::Unsupported,
        "upstream.unsupported",
        Some(json!({"Unsupported":{"feature":feature}})),
      ),
      Error::Malformed(_) => (ErrorKind::Upstream, "upstream.malformed", None),
      Error::McpRead(diagnostic) => match diagnostic.unsupported_feature() {
        Some(feature) => (
          ErrorKind::Unsupported,
          "upstream.unsupported",
          Some(json!({"Unsupported":{"feature":feature}, "mcp_read":diagnostic})),
        ),
        None => (ErrorKind::Upstream, "upstream.malformed", Some(json!({"mcp_read":diagnostic}))),
      },
      Error::Upstream { status, retry_after_ms, .. } => (
        ErrorKind::Upstream,
        "upstream.failed",
        Some(json!({"status":status,"retry_after_ms":retry_after_ms})),
      ),
      Error::McpCallHttp { status, retry_after_ms } => (
        ErrorKind::Upstream,
        "upstream.failed",
        Some(json!({"status":status,"retry_after_ms":retry_after_ms})),
      ),
      Error::SearchJsonForbidden => {
        (ErrorKind::Upstream, "search.searxng_forbidden", Some(json!({"status":403})))
      }
      Error::PoolCoolingDown { retry_after_ms, .. } => (
        ErrorKind::Upstream,
        "account.pool_cooling_down",
        Some(json!({"retry_after_ms":retry_after_ms})),
      ),
      Error::Transport(_) | Error::ReadDeadline => {
        (ErrorKind::Upstream, "upstream.transport", None)
      }
      Error::Renewal { expires_at } => {
        (ErrorKind::Upstream, "upstream.credential_expired", Some(json!({"expires_at":expires_at})))
      }
    };
    Self { kind, code: Some(code), message: error.to_string(), details }
  }
}

/// Admits storage work asynchronously, then runs it on the shared blocking pool.
///
/// Application use cases read and write the databases - `wish.sqlite` through a session or the
/// storage, `management.sqlite` through the index - inside `blocking`. The one exception is saving
/// a session's index record where the session changes (`SessionSlot::persist_index`, and the model
/// calls saved beside it when an operation ends): a single small write, which the engine's event
/// callbacks make too, and they cannot await.
pub async fn blocking<T: Send + 'static>(
  f: impl FnOnce() -> Result<T, ApplicationError> + Send + 'static,
) -> Result<T, ApplicationError> {
  crate::utils::blocking::io(f).await.map_err(ApplicationError::internal)?
}

pub async fn package_work<T: Send + 'static>(
  compress: bool,
  work: impl FnOnce() -> Result<T, ApplicationError> + Send + 'static,
) -> Result<T, ApplicationError> {
  if compress {
    crate::utils::blocking::cpu(work).await.map_err(ApplicationError::internal)?
  } else {
    blocking(work).await
  }
}
impl From<crate::storage::repository_error::RepositoryError> for ApplicationError {
  fn from(error: crate::storage::repository_error::RepositoryError) -> Self {
    use crate::storage::repository_error::RepositoryError;
    match error {
      RepositoryError::Conflict(message) => Self::conflict(message),
      RepositoryError::RestoreConflict(code, message) => Self::conflict(message).with_code(code),
      RepositoryError::Invalid(message) => Self::invalid(message),
      RepositoryError::SessionHasSubagents => {
        Self::conflict(error.to_string()).with_code("session.has_subagents")
      }
      RepositoryError::SessionTreeChanged => {
        Self::conflict(error.to_string()).with_code("session.tree_changed")
      }
      RepositoryError::FolderContentsChanged => {
        Self::conflict(error.to_string()).with_code("folder.contents_changed")
      }
      RepositoryError::LinkedPathIsDirectory => {
        Self::invalid(error.to_string()).with_code("library.link_is_directory")
      }
      RepositoryError::ExportTooLarge => {
        Self::invalid(error.to_string()).with_code("archive.export_too_large")
      }
      RepositoryError::Missing => Self::not_found(),
      RepositoryError::MissingNamed(message) => Self { message, ..Self::not_found() },
      other => Self::internal(other),
    }
  }
}

impl From<crate::task::TaskError> for ApplicationError {
  fn from(error: crate::task::TaskError) -> Self {
    use crate::task::TaskError;
    match error {
      TaskError::Terminal(failure) => {
        use crate::task::TerminalError;
        let code = match failure {
          TerminalError::InvalidShell => "terminal.invalid_shell",
          TerminalError::InvalidSize => "terminal.invalid_size",
          TerminalError::OpenLimit => "terminal.open_limit",
          TerminalError::InvalidInput => "terminal.invalid_input",
          TerminalError::InputLimit => "terminal.input_limit",
          TerminalError::InputBusy => "terminal.input_busy",
          TerminalError::InputWriterClosed => {
            return Self::unknown(failure.to_string()).with_code("terminal.input_writer_closed");
          }
        };
        Self::invalid(failure.to_string()).with_code(code)
      }
      TaskError::InvalidArguments(message) => Self::invalid(message),
      TaskError::ExecutionNotFound(_) => {
        Self { code: None, kind: ErrorKind::NotFound, message: error.to_string(), details: None }
      }
      TaskError::Interrupted | TaskError::Closed => Self::conflict(error.to_string()),
      TaskError::Unknown(message) => Self::unknown(message),
      TaskError::Io(error) => Self::internal(error),
    }
  }
}
