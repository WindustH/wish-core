//! Authorization for commands issued by a session's shell.
use super::{app::App, error::ApplicationError, session::SessionSlot};
use std::sync::Arc;
pub async fn authenticate_session(
  app: &Arc<App>,
  id: &str,
  supplied: Option<&str>,
) -> Result<Arc<SessionSlot>, ApplicationError> {
  // A shell holding a token belongs to a session that is open, so there is nothing to load.
  let slot = app.sessions.lock().await.get(id).cloned();
  let Some(slot) = slot.filter(|slot| {
    supplied.is_some_and(|supplied| crate::utils::token::matches(&slot.bridge_token, supplied))
  }) else {
    return Err(ApplicationError::unauthorized());
  };
  slot.require_live()?;
  Ok(slot)
}

/// The two session-management HTTP mutations accept either the operator credential or a live
/// shell bridge. Never accept a body/header claim about which session the bearer belongs to.
pub async fn management_actor(
  app: &App,
  bearer: Option<&str>,
) -> Result<Option<super::session::Descriptor>, ApplicationError> {
  let Some(bearer) = bearer else {
    return if app.bearer_token.is_none() {
      Ok(None)
    } else {
      Err(ApplicationError::unauthorized())
    };
  };
  if app.bearer_token.as_deref().is_some_and(|key| crate::utils::token::matches(key, bearer)) {
    return Ok(None);
  }
  // Issued shell credentials have a fixed length. Never enumerate stored/cold sessions.
  if bearer.len() != 64 {
    return Err(ApplicationError::unauthorized());
  }
  let actor = app
    .sessions
    .lock()
    .await
    .values()
    .find(|slot| crate::utils::token::matches(&slot.bridge_token, bearer))
    .cloned()
    .ok_or_else(ApplicationError::unauthorized)?;
  actor.require_live()?;
  let descriptor = actor.get_descriptor();
  if !descriptor.tools.shell {
    return Err(ApplicationError::conflict("shell is disabled for this session"));
  }
  if !descriptor.tools.sessions {
    return Err(ApplicationError::conflict(
      "Session management is disabled for this session. The user can enable it in the session's settings.",
    ));
  }
  Ok(Some(descriptor))
}
