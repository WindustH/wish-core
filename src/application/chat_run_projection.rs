//! Recover the edge between the engine transaction and the management catalog write. Only dirty
//! keys are touched; no slots, shells, histories or session lists are opened.
use super::{
  app::App,
  error::{ApplicationError, blocking},
};
use std::sync::Arc;

pub(super) async fn repair(app: &Arc<App>) -> Result<(), ApplicationError> {
  let mut after = String::new();
  let mut updated = false;
  loop {
    let storage = app.storage.clone();
    let page = blocking(move || Ok(storage.chat_run_dirty_page(after)?)).await?;
    if page.is_empty() {
      break;
    }
    after = page.last().unwrap().clone();
    for key in page {
      let hex_id = key
        .strip_prefix("session/")
        .ok_or_else(|| ApplicationError::internal("invalid chat run projection key"))?;
      let id = String::from_utf8(hex::decode(hex_id).map_err(ApplicationError::internal)?)
        .map_err(ApplicationError::internal)?;
      // Creation, deletion, archive and restore lock this too. Read the row *after* entering,
      // so an old incarnation's journal cannot project onto a restored session with the same id.
      let guard = app.lock_session_open(&id).await;
      let storage = app.storage.clone();
      let management = app.management.clone();
      updated |= blocking(move || {
        let _guard = guard;
        let Some(run) = storage.chat_run_projection(key.clone(), true)? else { return Ok(false) };
        let updated = management.project_chat_run(&id, run)?;
        storage.ack_chat_run(key, run)?;
        Ok(updated)
      })
      .await?;
    }
  }
  if updated {
    // Repair changes what the existing list projects, not the live completion stream.
    let _ = app.events.send(serde_json::json!({"type":"list_changed"}));
  }
  Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Seen {
  sequence: u64,
  token: String,
}

pub(crate) async fn see(app: Arc<App>, id: String, request: Seen) -> Result<(), ApplicationError> {
  app.lifecycle.require_open()?;
  use crate::session::{Session, UnseenCompletion};
  let token = uuid::Uuid::parse_str(&request.token)
    .ok()
    .filter(|token| {
      token.get_version() == Some(uuid::Version::Random) && token.to_string() == request.token
    })
    .ok_or_else(|| ApplicationError::invalid("invalid completion token"))?;
  if request.sequence > i64::MAX as u64 {
    return Err(ApplicationError::invalid("invalid completion sequence"));
  }
  let mark = UnseenCompletion { sequence: request.sequence, token };
  let guard = app.lock_session_open(&id).await;
  let slot = app.cached_session(&id).await;
  blocking(move || {
    let _guard = guard;
    let key = Session::build_key(&id);
    let projection = if let Some(slot) = &slot {
      slot.require_live()?;
      slot.see_completion(&app.storage, &key, mark)?
    } else {
      // Neither a receipt nor a stale retry needs to open a closed session or cause recovery.
      if !app.management.exists(&id)? {
        return Err(ApplicationError::not_found());
      }
      app.storage.see_completion(key.clone(), mark)?
    };
    let Some(projection) = projection else { return Ok(()) };
    match app.management.project_chat_run(&id, projection) {
      Ok(_) => {
        if let Err(error) = app.storage.ack_chat_run(key, projection) {
          eprintln!("acknowledging completion read projection: {error}");
        }
      }
      Err(error) => eprintln!("completion read index: {error}"),
    }
    if let Some(slot) = slot {
      slot.announce_change();
    } else {
      let _ = app.events.send(serde_json::json!({"type":"session_changed","id":id,
        "status":{"last_run":projection.run,"unseen_completion":null}}));
    }
    Ok(())
  })
  .await
}
