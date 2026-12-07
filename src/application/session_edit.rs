//! Session edits shared by HTTP and peer commands. Owns revision checks and execution coordination.
mod deletion;
pub(crate) mod subtree;
use super::{
  app::App,
  compaction_item,
  error::{ApplicationError, blocking},
  session::{SessionSlot, selection::PendingSelection},
};
use crate::session::{Session, SessionConfig};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::OwnedMutexGuard;
/// Changes a session as `PATCH /sessions/{id}` does, for the user or through the bridge.
pub async fn update(
  app: Arc<App>,
  slot: Arc<SessionSlot>,
  if_match: Option<String>,
  input: Value,
) -> Result<Value, ApplicationError> {
  let custom = input
    .get("custom_instructions")
    .map(|value| {
      let text = value
        .as_str()
        .ok_or_else(|| ApplicationError::invalid("custom_instructions must be a string"))?;
      if text.len() > crate::session::MAX_CUSTOM_INSTRUCTIONS {
        return Err(ApplicationError::invalid("custom instructions exceed 64 KiB"));
      }
      Ok(text.to_owned())
    })
    .transpose()?;
  let _update = slot.update_lock.clone().lock_owned().await;
  // Names belong to the descriptor, not the executing session. Do not wait
  // for the execution mutex or disturb a pending model selection.
  if input.as_object().is_some_and(|object| object.len() == 1 && object.contains_key("name")) {
    return rename(slot, if_match, &input).await;
  }
  match slot.lock_idle().await {
    None => stage_selection(app, slot, if_match, input).await,
    Some(session) => update_idle(app, slot, session, if_match, input, custom).await,
  }
}
async fn rename(
  slot: Arc<SessionSlot>,
  if_match: Option<String>,
  input: &Value,
) -> Result<Value, ApplicationError> {
  let name = input["name"]
    .as_str()
    .ok_or_else(|| ApplicationError::invalid("name must be a string"))?
    .to_owned();
  blocking(move || {
    slot.require_live()?;
    slot.edit_descriptor(if_match.as_deref(), |next| {
      next.name = name;
      Ok(())
    })?;
    Ok(slot.describe())
  })
  .await
}
async fn stage_selection(
  app: Arc<App>,
  slot: Arc<SessionSlot>,
  if_match: Option<String>,
  input: Value,
) -> Result<Value, ApplicationError> {
  let object = input.as_object().ok_or_else(|| ApplicationError::invalid("expected an object"))?;
  if object.contains_key("custom_instructions") {
    return Err(
      ApplicationError::conflict("instructions can change only while the session is idle")
        .with_code("session.settings_locked"),
    );
  }
  if object.keys().any(|key| !["provider", "config"].contains(&key.as_str())) {
    return Err(
      ApplicationError::conflict("only model and reasoning settings can change while running")
        .with_code("session.settings_locked"),
    );
  }
  let config: SessionConfig = serde_json::from_value(
    input.get("config").cloned().ok_or_else(|| ApplicationError::invalid("config required"))?,
  )
  .map_err(|e| ApplicationError::invalid(e.to_string()))?;
  let config = slot.configure_tools(config)?;
  blocking(move || {
    slot.require_live()?;
    slot.stage_selection(&app, if_match.as_deref(), input.get("provider"), config)?;
    Ok(slot.describe())
  })
  .await
}
/// What a config change does to the descriptor's provider.
enum Selection {
  /// Staged, for an encrypted item to be translated at the next run boundary.
  Staged(Box<PendingSelection>),
  /// Made now.
  Made(String),
}
async fn update_idle(
  app: Arc<App>,
  slot: Arc<SessionSlot>,
  mut session: OwnedMutexGuard<Session>,
  if_match: Option<String>,
  input: Value,
  custom: Option<String>,
) -> Result<Value, ApplicationError> {
  slot.require_live()?;
  let object = input.as_object().ok_or_else(|| ApplicationError::invalid("expected an object"))?;
  if let Some(key) = object.keys().find(|key| {
    !["name", "provider", "config", "metadata", "custom_instructions"].contains(&key.as_str())
  }) {
    return Err(ApplicationError::invalid(format!("unknown field: {key}")));
  }
  slot.check_revision(if_match.as_deref())?;
  if custom.is_some() && session.custom_instructions().is_none() {
    return Err(ApplicationError::conflict("an older system instruction cannot be safely identified for replacement; it was left unchanged")
      .with_code("session.instructions_legacy_ambiguous"));
  }
  let name = input
    .get("name")
    .map(|name| name.as_str().ok_or_else(|| ApplicationError::invalid("name must be a string")))
    .transpose()?
    .map(str::to_owned);
  let descriptor = slot.get_descriptor();
  let mut provider = descriptor.pending_selection.map_or(descriptor.provider, |p| p.provider);
  if let Some(value) = input.get("provider") {
    provider = value
      .as_str()
      .ok_or_else(|| ApplicationError::invalid("provider must be a string"))?
      .to_owned();
    app.get_provider(&provider)?;
    if input.get("config").is_none() {
      return Err(ApplicationError::invalid("provider changes require config"));
    }
  }
  let config = input
    .get("config")
    .map(|v| {
      serde_json::from_value(v.clone()).map_err(|e| ApplicationError::invalid(e.to_string()))
    })
    .transpose()?;
  let config = config.map(|config| slot.configure_tools(config)).transpose()?;
  let metadata = input.get("metadata").cloned();
  if metadata.as_ref().is_some_and(|value| value.to_string().len() > 64 * 1024) {
    return Err(ApplicationError::invalid("session metadata exceeds 64 KiB"));
  }
  blocking(move || {
    let mut selection = None;
    let mut immediate = None;
    if let Some(config) = config {
      app.get_provider(&provider)?;
      // An encrypted item the next provider cannot read, and that has no handoff yet, is
      // translated at the next run boundary, while the current provider can still read it.
      let conversation = session.build_request()?.conversation;
      if conversation.iter().any(|message| compaction_item::needs_handoff(message, &provider)) {
        selection = Some(Selection::Staged(Box::new(PendingSelection { provider, config })));
      } else {
        immediate = Some(config);
        selection = Some(Selection::Made(provider));
      }
    }
    slot.edit_settings(&mut session, if_match.as_deref(), immediate, metadata, custom, |next| {
      if let Some(name) = name {
        next.name = name;
      }
      match selection {
        Some(Selection::Staged(pending)) => next.pending_selection = Some(*pending),
        Some(Selection::Made(provider)) => {
          next.provider = provider;
          next.pending_selection = None;
        }
        None => {}
      }
    })?;
    Ok(slot.describe())
  })
  .await
}
/// Deletes a session's storage, owned files, scratch directory and index record.
pub async fn delete(
  app: &Arc<App>,
  id: &str,
  force: bool,
  creator: Option<String>,
) -> Result<(), ApplicationError> {
  let owner = app.clone();
  let id = id.to_owned();
  app
    .lifecycle
    .while_open(|| {
      app
        .lifecycle
        .tasks
        .spawn(async move { deletion::delete_one(&owner, &id, force, creator.as_deref()).await })
    })
    .ok_or_else(ApplicationError::shutting_down)?
    .await
    .map_err(ApplicationError::internal)?
}

use crate::storage::management::archives::PendingRelease;
pub(super) struct ReleaseTarget {
  pub id: String,
  pub slot: Option<Arc<SessionSlot>>,
  pub record: Value,
  pub parent_id: Option<String>,
  pub journal: PendingRelease,
  pub idle: Option<OwnedMutexGuard<Session>>,
  _admission: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
  _publication: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
  _edit: Option<OwnedMutexGuard<()>>,
  _opening: OwnedMutexGuard<()>,
  _draft: OwnedMutexGuard<()>,
}
fn busy_tools() -> ApplicationError {
  ApplicationError::conflict(
    "close the terminal or browser and wait for running tools before archiving",
  )
  .with_code("archive.running_work")
}
fn check_tools_idle(slot: &SessionSlot) -> Result<(), ApplicationError> {
  if slot.tools.background.is_active()
    || !slot.tools.browser.can_unload()
    || slot.tools.tasks().is_some_and(|tasks| tasks.has_live_processes())
  {
    Err(busy_tools())
  } else {
    Ok(())
  }
}

/// All members are prepared in ID order with their opening/edit/idle/publication locks.
/// Close admission without waiting for a tool, then recheck anything started since prepare.
/// Each target owns the guard through commit and cleanup, including error unwinding.
pub(super) fn seal_release(targets: &mut [ReleaseTarget]) -> Result<(), ApplicationError> {
  for target in targets {
    if let Some(slot) = &target.slot {
      target._admission = Some(slot.admission.clone().try_write_owned().map_err(|_| busy_tools())?);
      check_tools_idle(slot)?;
    }
  }
  Ok(())
}

pub(super) async fn prepare_release(
  app: &Arc<App>,
  id: &str,
  protect_tools: bool,
) -> Result<ReleaseTarget, ApplicationError> {
  let _draft = super::draft_uploads::lock_owner(app, id).await;
  let _opening = app.lock_session_open(id).await;
  let slot = app.cached_session(id).await;
  let _edit =
    if let Some(slot) = &slot { Some(slot.update_lock.clone().lock_owned().await) } else { None };
  let mut idle = None;
  let mut publication = None;
  if let Some(slot) = &slot {
    slot.require_live()?;
    idle = Some(slot.lock_idle().await.ok_or_else(|| {
      ApplicationError::conflict("interrupt and wait for the session before deleting or packaging")
        .with_code("session.running")
    })?);
    publication = Some(slot.blob_publication.clone().try_write_owned().map_err(|_| {
      ApplicationError::conflict("files are being added to this session")
        .with_code("session.files_pending")
    })?);
    if protect_tools {
      check_tools_idle(slot)?;
    }
  }
  let db = app.management.clone();
  let storage = app.storage.clone();
  let target = id.to_owned();
  let record = blocking(move || {
    let mut record = db.read(&target)?;
    let mut descriptor: super::session::Descriptor =
      serde_json::from_value(record["session"].clone()).map_err(ApplicationError::internal)?;
    let committed = Session::read_settings_commit(&storage, &target)?;
    if descriptor.restore_settings_commit(committed.as_ref()) {
      record["session"] = serde_json::to_value(descriptor).map_err(ApplicationError::internal)?;
    }
    Ok(record)
  })
  .await?;
  let (parent_id, journal) = release_metadata(id, &record)?;
  Ok(ReleaseTarget {
    parent_id,
    id: id.to_owned(),
    slot,
    record,
    journal,
    idle,
    _admission: None,
    _publication: publication,
    _edit,
    _opening,
    _draft,
  })
}

fn release_metadata(
  id: &str,
  record: &Value,
) -> Result<(Option<String>, PendingRelease), ApplicationError> {
  let temp: Option<std::path::PathBuf> =
    serde_json::from_value(record["session"]["temp_dir"].clone())
      .map_err(ApplicationError::internal)?;
  if let Some(path) = &temp {
    super::session_temp::validate(id, path)?;
  }
  // Keep relationship metadata through packaging, which takes (and scrubs) the record.
  let parent_id = record["session"]["parent_id"].as_str().map(str::to_owned);
  Ok((parent_id, PendingRelease { temp_dir: temp, archive_id: None }))
}

pub(super) async fn export(
  app: &Arc<App>,
  id: &str,
  options: super::archives::Include,
  actor: Option<&super::session::Descriptor>,
) -> Result<Value, ApplicationError> {
  let mut target = prepare_release(app, id, false).await?;
  if let Some(actor) = actor
    && !super::peer_commands::may_manage_id(
      actor,
      id,
      target.record["session"]["created_by"].as_str(),
    )
  {
    return Err(ApplicationError {
      code: None,
      kind: super::error::ErrorKind::Forbidden,
      message: "you cannot export this session".into(),
      details: Some(json!({"refused_ids":[id]})),
    });
  }
  let owner = app.clone();
  super::error::package_work(true, move || {
    let sender = target.idle.as_ref().map(|session| session.create_sender());
    let _frozen = sender.as_ref().map(|sender| sender.freeze_publication()).transpose()?;
    let manifest =
      super::archives::session::pack(&owner, &target.id, target.record.take(), options, true)?;
    super::archives::persist(&owner, &manifest, None)?;
    Ok(manifest)
  })
  .await
}

pub(super) async fn finish_target(
  app: &Arc<App>,
  mut target: ReleaseTarget,
  // Solo archives use the catalog's legacy pending column; group/folder releases use
  // one per-session journal tied to the shared ZIP.
  solo_archive: Option<&str>,
) -> Result<(), ApplicationError> {
  let id = target.id.as_str();
  let slot = &target.slot;
  let idle = target.idle.take();
  let temp = target.journal.temp_dir.clone();
  // Active writers were refused before packaging. Retire the idle managers only once
  // the catalog has committed, so failed packages leave the live session usable.
  let shutdown = if let Some(slot) = slot {
    let shell = slot.tools.tasks();
    let (_, _, result) = tokio::join!(
      slot.tools.background.shutdown(),
      slot.tools.browser.set_enabled(false),
      async {
        if let Some(shell) = shell {
          shell.shutdown().await?;
        }
        Ok::<_, crate::task::TaskError>(())
      }
    );
    result
  } else {
    Ok(())
  };
  app.mcp.close_session(id);
  app.previews.revoke(id, None);
  let storage = app.storage.clone();
  let owner = id.to_owned();
  let deletion = blocking(move || {
    shutdown?;
    if let Some(mut session) = idle {
      session.delete()?;
    } else {
      Session::delete_closed(&storage, &owner)?;
    }
    Ok::<_, ApplicationError>(())
  })
  .await;
  app.sessions.lock().await.remove(id);
  if let Some(slot) = slot {
    let _ = slot.events.send(json!({"type":"deleted"}));
  }
  let _ = app.events.send(json!({"type":"session_deleted","id":id,"parent_id":target.parent_id}));
  deletion?;
  detach_files(app, id, temp).await?;
  let db = app.management.clone();
  let owner = id.to_owned();
  let pending_archive = solo_archive.map(str::to_owned);
  blocking(move || {
    if let Some(id) = pending_archive {
      db.finish_release(&id)?;
    } else {
      db.finish_delete(&owner)?;
    }
    Ok(())
  })
  .await?;
  app.reclaim.notify_one();
  Ok(())
}
pub(super) async fn detach_files(
  app: &App,
  id: &str,
  temp: Option<std::path::PathBuf>,
) -> Result<(), ApplicationError> {
  if let Some(path) = &temp {
    super::session_temp::validate(id, path)?;
  }
  for dir in temp.into_iter().chain([app.data_dir.shell(id), app.data_dir.blobs(id)]) {
    super::session_reclaim::detach(app, &dir).await?;
  }
  Ok(())
}
