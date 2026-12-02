//! Operator-confirmed permanent removal. A preview is an observation, never a lock.
use super::{
  deletion::{BusyWork, busy_work, refuse_busy},
  *,
};
use crate::application::error::ErrorKind;
use crate::storage::management::archives::SessionTree;
use tokio::time::{Duration, timeout};

fn stale_if_missing(error: ApplicationError) -> ApplicationError {
  if error.kind == ErrorKind::NotFound { ApplicationError::tree_changed() } else { error }
}

async fn inspect_members(slots: Vec<Arc<SessionSlot>>) -> Result<BusyWork, ApplicationError> {
  if slots.is_empty() {
    return Ok(BusyWork::default());
  }
  blocking(move || {
    let mut busy = BusyWork::default();
    for slot in slots {
      let member = slot.get_descriptor();
      let work = busy_work(&slot, &member.id)?;
      busy.omitted = busy.omitted.saturating_add(work.omitted);
      for mut row in work.rows {
        row["session_id"] = json!(member.id);
        row["session_name"] = json!(member.name);
        busy.rows.push(row);
      }
    }
    Ok(busy)
  })
  .await
}
async fn observed(app: &App, tree: &SessionTree) -> Result<BusyWork, ApplicationError> {
  // Hold the cache mutex only to pin open slots. Never open cold members for preview.
  let slots = {
    let cache = app.sessions.lock().await;
    tree.members.iter().filter_map(|m| cache.get(&m.id).cloned()).collect()
  };
  inspect_members(slots).await
}
pub(crate) async fn preview(app: Arc<App>, root: String) -> Result<Value, ApplicationError> {
  let db = app.management.clone();
  let (tree, name, revision) = blocking(move || {
    let tree = db.session_tree(&root)?;
    let revision = tree.revision()?;
    let name = db.read(&root)?["session"]["name"].take();
    Ok((tree, name, revision))
  })
  .await?;
  let busy = observed(&app, &tree).await?;
  Ok(
    json!({"root_id":tree.root,"name":name,"included_sessions":tree.members.len(),"revision":revision,"busy":busy.rows,"busy_omitted":busy.omitted}),
  )
}
pub(crate) async fn remove(
  app: Arc<App>,
  root: String,
  revision: String,
) -> Result<(), ApplicationError> {
  let owner = app.clone();
  app
    .lifecycle
    .while_open(|| app.lifecycle.tasks.spawn(execute(owner, root, revision)))
    .ok_or_else(ApplicationError::shutting_down)?
    .await
    .map_err(ApplicationError::internal)?
}
async fn prepare_member(app: &Arc<App>, id: &str) -> Result<ReleaseTarget, ApplicationError> {
  let draft = crate::application::draft_uploads::lock_owner(app, id).await;
  let opening = app.lock_session_open(id).await;
  let db = app.management.clone();
  let owner = id.to_owned();
  let (parent_id, journal) = blocking(move || release_metadata(&owner, &db.read(&owner)?)).await?;
  let slot = app.cached_session(id).await;
  let mut target = ReleaseTarget {
    id: id.into(),
    slot: slot.clone(),
    record: Value::Null,
    parent_id,
    journal,
    idle: None,
    _admission: None,
    _publication: None,
    _edit: None,
    _opening: opening,
    _draft: draft,
  };
  if let Some(slot) = slot {
    slot.require_live()?;
    // Like a leaf, acquire edit/idle/publication/admission in order. Never interrupt or
    // wait for a long-running tool: a contended guard triggers a fresh busy observation.
    let occupied = || ApplicationError::conflict("session is busy; review and try again");
    target._edit = Some(slot.update_lock.clone().try_lock_owned().map_err(|_| occupied())?);
    target.idle = Some(slot.session.clone().try_lock_owned().map_err(|_| occupied())?);
    target._publication = Some(slot.blob_publication.clone().try_write_owned().map_err(|_| {
      ApplicationError::conflict("files are being added to this session")
        .with_code("session.files_pending")
    })?);
    target._admission = Some(slot.admission.clone().try_write_owned().map_err(|_| occupied())?);
  }
  Ok(target)
}
async fn execute(app: Arc<App>, root: String, revision: String) -> Result<(), ApplicationError> {
  let db = app.management.clone();
  let tree = blocking(move || {
    let tree = db.session_tree(&root)?;
    if tree.revision()? != revision {
      return Err(ApplicationError::tree_changed());
    }
    Ok(tree)
  })
  .await
  .map_err(stale_if_missing)?;
  let mut targets = Vec::with_capacity(tree.members.len());
  let prepare = async {
    refuse_busy(observed(&app, &tree).await?)?;
    for member in &tree.members {
      // Bound waiting for competing releases, not the size or total duration of an
      // otherwise uncontended tree. Partial preparation has no durable effects.
      let target = timeout(Duration::from_secs(15), prepare_member(&app, &member.id))
        .await
        .map_err(|_| ApplicationError::not_settled())??;
      targets.push(target);
    }
    refuse_busy(inspect_members(targets.iter().filter_map(|t| t.slot.clone()).collect()).await?)
  }
  .await;
  if let Err(error) = prepare {
    drop(targets);
    // Structural changes invalidate this confirmation even if a member is also busy.
    let db = app.management.clone();
    let tree = blocking(move || {
      db.check_session_tree(&tree)?;
      Ok(tree)
    })
    .await?;
    if error.kind == ErrorKind::Conflict && error.details.is_none() {
      refuse_busy(observed(&app, &tree).await?)?;
    }
    return Err(stale_if_missing(error));
  }
  let db = app.management.clone();
  let targets = blocking(move || {
    let slots: Vec<_> = targets.iter().filter_map(|t| t.slot.as_deref()).collect();
    let journals: Vec<_> = targets.iter().map(|t| (t.id.as_str(), &t.journal)).collect();
    SessionSlot::commit_removals(&slots, || Ok(db.release_session_group(&tree, &journals, None)?))?;
    Ok(targets)
  })
  .await
  .map_err(stale_if_missing)?;
  // The catalog is already committed. A filesystem failure is recoverable, not an
  // HTTP failure inviting a retry of an already-completed destructive operation.
  for target in targets {
    let id = target.id.clone();
    if let Err(error) = finish_target(&app, target, None).await {
      eprintln!("deleted session {id}: cleanup pending: {error}");
    }
  }
  Ok(())
}
