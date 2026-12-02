//! User terminal access uses the same session shell configuration and lifecycle as model tasks.
use super::{app::App, error::ApplicationError};
use crate::task::TerminalRequest;
use serde_json::Value;
use std::sync::Arc;

pub async fn execute(
  app: Arc<App>,
  id: String,
  request: TerminalRequest,
) -> Result<Value, ApplicationError> {
  app.lifecycle.require_open()?;
  let slot = app.get_session(&id).await?;
  let launch = matches!(request, TerminalRequest::Start { .. });
  let writes = launch || matches!(request, TerminalRequest::Write { .. });
  if launch {
    slot.check_admission()?;
    if slot.get_descriptor().tools.shell {
      slot.ensure_working_directory().await?;
    }
  }
  let publication = if launch { Some(slot.publication().await?) } else { None };
  let admission = writes.then(|| slot.admit()).transpose()?;
  slot.require_live()?;
  if writes && !slot.get_descriptor().tools.shell {
    return Err(ApplicationError::conflict("shell is disabled for this session"));
  }
  let manager = slot.tools.task_manager().await?;
  let settings = app.config_file.lock().await.config.terminal.clone();
  let mut result = app
    .lifecycle
    .until_shutdown(manager.terminal(request, settings.clone(), (admission, publication)))
    .await??;
  result["settings"] = serde_json::to_value(settings).map_err(ApplicationError::internal)?;
  Ok(result)
}

/// A queued WebSocket frame owns its admission until the write completes or is dropped.
pub struct SocketInput {
  terminal: Arc<crate::task::Terminal>,
  _admission: tokio::sync::OwnedRwLockReadGuard<()>,
}
impl SocketInput {
  pub async fn write(self, data: String) -> Result<(), ApplicationError> {
    Ok(self.terminal.write(data).await?)
  }
}
pub async fn admit_socket_input(
  app: &Arc<App>,
  id: &str,
  terminal_id: &str,
) -> Result<SocketInput, ApplicationError> {
  let slot = app.get_session(id).await?;
  let admission = slot.admit()?;
  if !slot.get_descriptor().tools.shell {
    return Err(ApplicationError::conflict("shell is disabled for this session"));
  }
  let terminal = slot.tools.task_manager().await?.connected_terminal(terminal_id)?;
  Ok(SocketInput { terminal, _admission: admission })
}
/// Authenticate and pin the session before upgrading a dedicated PTY connection.
pub async fn connect(
  app: &Arc<App>,
  id: &str,
  terminal_id: &str,
) -> Result<Arc<crate::task::Terminal>, ApplicationError> {
  app.lifecycle.require_open()?;
  let slot = app.get_session(id).await?;
  slot.require_live()?;
  if !slot.get_descriptor().tools.shell {
    return Err(ApplicationError::conflict("shell is disabled for this session"));
  }
  Ok(slot.tools.task_manager().await?.connected_terminal(terminal_id)?)
}
