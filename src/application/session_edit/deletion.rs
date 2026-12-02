//! Hard deletion is not an archive: idle consoles and queued input may be discarded.
//! Pre-commit cancellation is reversible at the registry level. Permanent shutdown is
//! reserved for finish_target, after the catalog has committed the cleanup journal.
use super::*;
use crate::application::error::ErrorKind;
use tokio::{
  sync::OwnedRwLockWriteGuard,
  time::{Duration, timeout},
};

const SETTLE: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct BusyWork {
  pub rows: Vec<Value>,
  pub omitted: usize,
}
impl BusyWork {
  pub fn details(&self) -> Value {
    json!({"busy": self.rows, "busy_omitted": self.omitted})
  }
}

/// A read-only probe, called on the blocking pool because terminal job inspection may use /proc.
pub(super) fn busy_work(slot: &SessionSlot, id: &str) -> Result<BusyWork, ApplicationError> {
  let mut busy = Vec::new();
  if let Some(phase) = slot.active_phase() {
    busy.push(json!({"kind":"run","id":id,"label":phase}));
  }
  let mut tasks = slot.tools.background.active_calls();
  let mut terminal = None;
  if let Some(shell) = slot.tools.tasks() {
    let active = shell.active_work()?;
    tasks.extend(active.tasks);
    terminal = active.terminal;
  }
  tasks.sort_unstable();
  const MAX_TASKS: usize = 32;
  let omitted = tasks.len().saturating_sub(MAX_TASKS);
  for (id, label) in tasks.into_iter().take(MAX_TASKS) {
    let label: String = label.chars().take(120).collect();
    busy.push(json!({"kind":"task","id":id,"label":label}));
  }
  if let Some(id) = terminal {
    busy.push(json!({"kind":"terminal","id":id,"label":"terminal"}));
  }
  if slot.tools.browser.client_connected() {
    busy.push(json!({"kind":"browser","id":id,"label":"browser"}));
  }
  Ok(BusyWork { rows: busy, omitted })
}
pub(super) fn refuse_busy(busy: BusyWork) -> Result<(), ApplicationError> {
  if busy.rows.is_empty() {
    Ok(())
  } else {
    Err(
      ApplicationError::conflict("session has running work; stop it before deleting")
        .with_code("session.running_work")
        .with_details(busy.details()),
    )
  }
}
async fn inspect(slot: &Arc<SessionSlot>, id: &str) -> Result<(), ApplicationError> {
  let slot = slot.clone();
  let id = id.to_owned();
  blocking(move || refuse_busy(busy_work(&slot, &id)?)).await
}
async fn stop_active(slot: &SessionSlot) -> Result<(), ApplicationError> {
  slot.interrupt();
  slot.tools.background.cancel_active();
  slot.tools.browser.disconnect_client();
  if let Some(tasks) = slot.tools.tasks() {
    tasks.stop_active().await?;
  }
  Ok(())
}

/// Queue one writer (do not cancel/requeue it): new readers cannot start work. A task
/// already admitted but not registered yet may need another stop/inspection pass.
async fn drain(
  slot: &Arc<SessionSlot>,
  id: &str,
  force: bool,
) -> Result<OwnedRwLockWriteGuard<()>, ApplicationError> {
  if !force {
    inspect(slot, id).await?;
  }
  if let Ok(guard) = slot.admission.clone().try_write_owned() {
    return Ok(guard);
  }
  let writer = slot.admission.clone().write_owned();
  tokio::pin!(writer);
  let mut tick = tokio::time::interval(Duration::from_millis(100));
  tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
  loop {
    tokio::select! { biased;
      guard = &mut writer => return Ok(guard),
      _ = tick.tick() => {
        if force { stop_active(slot).await?; } else { inspect(slot,id).await?; }
      }
    }
  }
}

async fn prepare(
  app: &Arc<App>,
  id: &str,
  force: bool,
  creator: Option<&str>,
) -> Result<ReleaseTarget, ApplicationError> {
  let draft = crate::application::draft_uploads::lock_owner(app, id).await;
  let opening = app.lock_session_open(id).await;
  let db = app.management.clone();
  let owner = id.to_owned();
  let creator = creator.map(str::to_owned);
  let record = blocking(move || {
    let record = db.read(&owner)?;
    if creator.as_deref().is_some_and(|c| record["session"]["created_by"].as_str() != Some(c)) {
      return Err(ApplicationError {
        code: None,
        kind: ErrorKind::Forbidden,
        message: "only a session you made can be deleted".into(),
        details: None,
      });
    }
    db.check_session_leaf(&owner)?;
    Ok(record)
  })
  .await?;
  let (parent_id, journal) = release_metadata(id, &record)?;
  let slot = app.cached_session(id).await;
  let mut target = ReleaseTarget {
    id: id.into(),
    slot: slot.clone(),
    record,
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
    let gate = drain(&slot, id, force).await?;
    if force {
      stop_active(&slot).await?;
    } else {
      inspect(&slot, id).await?;
    }
    // Operations may need update_lock to finish a model boundary. Wait for the run
    // without holding edit, then acquire edit/idle in their ordinary order. Admission
    // is already closed, including to automatic reschedules.
    if force {
      let mut idle = slot.session.clone().lock_owned().await;
      if !idle.get_state().is_stable() {
        let owner = slot.clone();
        blocking(move || {
          idle.settle_interrupted()?;
          owner.refresh_status(&idle);
          owner.persist_index()
        })
        .await?;
      } else {
        drop(idle);
      }
      // A detached tool can survive its model turn. Do not retain edit or idle
      // while waiting for one to unwind; it may itself need a session boundary.
      while slot.tools.background.is_active() {
        stop_active(&slot).await?;
        tokio::time::sleep(Duration::from_millis(25)).await;
      }
      // Model-dispatched work could register before its interrupted turn unwound.
      stop_active(&slot).await?;
    }
    target._edit = Some(slot.update_lock.clone().lock_owned().await);
    target.idle = Some(slot.session.clone().lock_owned().await);
    // Transition from the provisional drain gate to the final gates in canonical
    // publication -> admission order. Never wait backwards for a publication reader.
    // Reserve our successor before releasing the drain lease. All tool admissions use
    // try_read, so no reader can slip through the transition (and the opening lock
    // excludes other destructive writers). Poll the reservation even in release builds.
    let next = slot.admission.clone().write_owned();
    tokio::pin!(next);
    let reservation = futures_util::poll!(&mut next);
    debug_assert!(reservation.is_pending());
    drop(gate);
    target._publication = Some(slot.blob_publication.clone().try_write_owned().map_err(|_| {
      ApplicationError::conflict("files are being added to this session")
        .with_code("session.files_pending")
    })?);
    target._admission = Some(next.await);
    inspect(&slot, id).await?;
    slot.require_live()?;
    target.parent_id = slot.get_descriptor().parent_id;
  }
  Ok(target)
}

pub(super) async fn delete_one(
  app: &Arc<App>,
  id: &str,
  force: bool,
  creator: Option<&str>,
) -> Result<(), ApplicationError> {
  let target = timeout(SETTLE, prepare(app, id, force, creator))
    .await
    .map_err(|_| ApplicationError::not_settled())??;
  let db = app.management.clone();
  let target = blocking(move || {
    let commit = || Ok(db.begin_delete(&target.id, &target.journal)?);
    if let Some(slot) = &target.slot {
      slot.commit_archive(commit)?;
    } else {
      commit()?;
    }
    Ok(target)
  })
  .await?;
  finish_target(app, target, None).await
}
