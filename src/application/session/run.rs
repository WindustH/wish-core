//! Running a session: starting an operation on request, scheduling a run when input arrives,
//! interrupting, and the operation itself.
//!
//! An operation holds the session from start to end and registers an `ExecutionControl`, which an
//! interrupt cancels. Starting one is serialized against shutdown (`Lifecycle::while_open`), so
//! none starts once shutdown has begun. The schedule epoch orders scheduled runs against
//! interrupts: a run scheduled before an interrupt does not start after it.
use super::{
  SessionSlot,
  selection::{SelectionBoundary, SwitchingModel},
  status::{SessionStatus, web_outcome},
};
use crate::application::{app::App, error::ApplicationError, provider::Provider};
use crate::{
  executor::{self, BoundaryResult, ExecutionControl},
  protocol::Message,
  session::{ChatRunOutcome, EntryId, InputMode, RunOutcome, Session, SessionError},
};
use serde_json::json;
use std::{
  collections::HashSet,
  sync::{Arc, atomic::Ordering},
};
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Operation {
  /// Consume the queued input and run turns until the model stops.
  Run,
  /// Compact the context now.
  Compact,
}

/// A grant lives only in this process. A cold owner with durable deferred backlog always starts
/// paused: old permissions cannot be recovered from queue membership or replayed receipts.
pub(super) struct DeferredDelivery {
  paused: bool,
  active: Option<Operation>,
  claimed: Option<EntryId>,
  ticket: Option<Uuid>,
  fresh_steers: HashSet<EntryId>,
}

impl DeferredDelivery {
  pub(super) fn reopened(session: &Session) -> Result<Self, SessionError> {
    Ok(Self {
      paused: session.first_deferred_input()?.is_some(),
      active: None,
      claimed: None,
      ticket: None,
      fresh_steers: HashSet::new(),
    })
  }
  fn issue(&mut self) -> Option<Uuid> {
    if self.paused || self.active == Some(Operation::Run) || self.ticket.is_some() {
      return None;
    }
    let ticket = Uuid::new_v4();
    self.ticket = Some(ticket);
    Some(ticket)
  }
  fn pause(&mut self) {
    self.paused = true;
    self.ticket = None;
  }
  fn requested_steer(&mut self, session: &Session) -> Result<bool, SessionError> {
    let mut requested = false;
    for id in self.fresh_steers.drain() {
      requested |= session.has_scheduled_input(Some(id))?;
    }
    Ok(requested)
  }
}

#[derive(Clone, Copy)]
enum Scheduled {
  Steer(Option<EntryId>),
  Deferred(Uuid),
}

impl SessionSlot {
  /// The session, unless an operation holds it. An operation that has just ended keeps it a moment
  /// longer - its status already reads as stopped while it records its end - and a request arriving
  /// then waits that out instead of being told the session is running.
  pub async fn lock_idle(&self) -> Option<OwnedMutexGuard<Session>> {
    if let Ok(guard) = self.session.clone().try_lock_owned() {
      return Some(guard);
    }
    if self.control.lock().unwrap().is_some() {
      return None;
    }
    tokio::time::timeout(std::time::Duration::from_millis(500), self.session.clone().lock_owned())
      .await
      .ok()
  }
  /// The session, or a conflict while an operation holds it.
  pub async fn lock_idle_or_conflict(&self) -> Result<OwnedMutexGuard<Session>, ApplicationError> {
    self
      .lock_idle()
      .await
      .ok_or_else(|| ApplicationError::conflict("session is running").with_code("session.running"))
  }
  /// Settles a session an operation left mid-step - the process stopped, or the run failed before
  /// it could settle - unless an operation still holds it. Returns whether the session is stable.
  fn settle_abandoned(&self, session: &mut Session) -> Result<bool, ApplicationError> {
    if session.get_state().is_stable() {
      return Ok(true);
    }
    if self.control.lock().unwrap().is_some() {
      return Ok(false);
    }
    session.settle_interrupted().map_err(ApplicationError::internal)?;
    self.refresh_status(session);
    Ok(true)
  }
  /// Starts an operation on request, refusing when the session is running or cannot run it.
  pub async fn start(
    self: &Arc<Self>,
    app: &App,
    operation: Operation,
  ) -> Result<(), ApplicationError> {
    self.check_admission()?;
    let epoch = self.get_schedule_epoch();
    let mut session = self.lock_idle_or_conflict().await?;
    let _admission = self.admit()?;
    let provider = self.execution_provider(app)?;
    if !self.settle_abandoned(&mut session)? {
      return Err(ApplicationError::conflict(
        "session has unfinished execution; inspect persisted state",
      ));
    }
    if operation == Operation::Compact && session.get_config().compaction.is_none() {
      return Err(ApplicationError::invalid("session has no compaction config"));
    }
    app
      .lifecycle
      .while_open(|| -> Result<(), ApplicationError> {
        let mut delivery = self.delivery.lock().unwrap();
        if epoch != self.get_schedule_epoch() {
          return Err(ApplicationError::conflict("operation was superseded by an interrupt"));
        }
        let requested = operation == Operation::Run;
        let control = self.begin_delivery(&mut session, operation, &mut delivery, None)?;
        app
          .lifecycle
          .tasks
          .spawn(self.clone().execute(provider, session, control, operation, requested));
        Ok(())
      })
      .unwrap_or_else(|| Err(ApplicationError::shutting_down()))
  }
  pub(super) fn enqueue_and_schedule(
    self: &Arc<Self>,
    app: &Arc<App>,
    message: Message,
    mode: InputMode,
    request: Option<(Uuid, String)>,
  ) -> Result<(EntryId, bool), ApplicationError> {
    let mut delivery = self.delivery.lock().unwrap();
    let (entry, appended) = self.sender.enqueue_input(message, mode, request)?;
    if mode.is_steer() {
      if appended && delivery.paused {
        delivery.fresh_steers.insert(entry);
      }
      let exact = (!appended).then_some(entry);
      self.schedule_for(app, Scheduled::Steer(exact));
    } else if appended && delivery.active != Some(Operation::Run) {
      match self.sender.first_deferred_input() {
        Ok(Some(first)) => {
          // If the only paused entries were removed, a truly new idle Q is not held by them.
          if first == entry {
            delivery.paused = false;
          }
          // A manual compact owns the mutex but is not a chat run. Grant independently from
          // this fresh send; its worker will wait for the owner and recheck stop and FIFO.
          if let Some(ticket) = delivery.issue() {
            self.schedule_for(app, Scheduled::Deferred(ticket));
          }
        }
        Ok(None) => {}
        Err(error) => {
          // The entry/receipt already committed; a failure to inspect it is not a failed send.
          delivery.pause();
          eprintln!("inspecting deferred input: {error}");
        }
      }
    }
    Ok((entry, appended))
  }

  pub(in crate::application) fn cancel_waiting_input(
    &self,
    entry: EntryId,
  ) -> Result<(), SessionError> {
    let delivery = self.delivery.lock().unwrap();
    if delivery.claimed == Some(entry) {
      return Err(SessionError::InvalidEntry(entry));
    }
    self.sender.cancel_queued_input(entry)
  }
  pub(in crate::application) fn move_waiting_input(
    &self,
    entry: EntryId,
    before: Option<EntryId>,
  ) -> Result<(), SessionError> {
    let delivery = self.delivery.lock().unwrap();
    if delivery.claimed == Some(entry) {
      return Err(SessionError::InvalidEntry(entry));
    }
    self.sender.move_queued_input(entry, before)
  }

  /// Existing background and interrupt schedulers can only start steering work.
  pub fn schedule(self: &Arc<Self>, app: &Arc<App>) {
    self.schedule_for(app, Scheduled::Steer(None));
  }

  /// Resumes an old steering receipt only when that exact entry still waits.
  pub(crate) fn schedule_input(self: &Arc<Self>, app: &Arc<App>, entry: EntryId) {
    self.schedule_for(app, Scheduled::Steer(Some(entry)));
  }

  fn schedule_for(self: &Arc<Self>, app: &Arc<App>, scheduled: Scheduled) {
    if matches!(scheduled, Scheduled::Steer(_))
      && let Err(error) = self.check_admission()
    {
      eprintln!("skipping scheduled run: {error}");
      return;
    }
    let epoch = self.get_schedule_epoch();
    let (slot, app) = (self.clone(), app.clone());
    let tasks = app.lifecycle.tasks.clone();
    tasks.spawn(async move {
      // Nothing has been claimed yet. Don't keep shutdown waiting for this owner
      // when the scheduler cannot begin an operation any more.
      let waiting = async {
        let session = slot.session.clone().lock_owned().await;
        if matches!(scheduled, Scheduled::Deferred(_)) {
          deferred_test_gate("before_claim").await;
        }
        session
      };
      let mut session = tokio::select! {
        biased;
        _ = app.lifecycle.stop.cancelled() => return,
        session = waiting => session,
      };
      let begun = app.lifecycle.while_open(|| -> Result<_, ApplicationError> {
        let mut delivery = slot.delivery.lock().unwrap();
        if epoch != slot.get_schedule_epoch() {
          return Ok(None);
        }
        let Ok(_admission) = slot.admit() else { return Ok(None) };
        let (claimed, requested) = match scheduled {
          Scheduled::Steer(entry) => {
            if !session.has_scheduled_input(entry)? {
              return Ok(None);
            }
            (None, delivery.requested_steer(&session)?)
          }
          Scheduled::Deferred(ticket) => {
            if delivery.paused || delivery.ticket != Some(ticket) {
              return Ok(None);
            }
            delivery.ticket = None;
            // Re-read the authoritative order and honor every move/cancellation that beat claim.
            let Some(entry) = session.first_deferred_input()? else { return Ok(None) };
            (Some(entry), false)
          }
        };
        let started = (|| {
          if !slot.settle_abandoned(&mut session)? {
            return Err(ApplicationError::conflict("session has unfinished execution"));
          }
          let provider = slot.execution_provider(&app)?;
          let control =
            slot.begin_delivery(&mut session, Operation::Run, &mut delivery, claimed)?;
          Ok(Some((provider, control, requested)))
        })();
        if started.is_err() && claimed.is_some() {
          delivery.pause();
        }
        started
      });
      match begun.unwrap_or(Ok(None)) {
        Ok(Some((provider, control, requested))) => {
          if matches!(scheduled, Scheduled::Deferred(_)) {
            deferred_test_gate("after_claim").await;
          }
          slot.execute(provider, session, control, Operation::Run, requested).await
        }
        Ok(None) => {}
        Err(error) => {
          let ending = failed_operation(error);
          slot.announce_failure(&ending);
          let _ = slot.events.send(ending);
        }
      }
    });
  }

  /// Cancels the running operation, if one runs, and any run scheduled so far. Returns whether one
  /// ran.
  pub fn interrupt(&self) -> bool {
    let mut delivery = self.delivery.lock().unwrap();
    delivery.pause();
    delivery.fresh_steers.clear();
    self.schedule_epoch.fetch_add(1, Ordering::SeqCst);
    if let Some(control) = self.control.lock().unwrap().as_ref() {
      control.cancel();
      true
    } else {
      false
    }
  }
  /// Interrupts on request: cancels the running operation, or settles a session one left mid-step.
  /// Returns whether there was either.
  pub fn interrupt_or_settle(&self) -> Result<bool, ApplicationError> {
    if self.interrupt() {
      return Ok(true);
    }
    if let Ok(mut session) = self.session.try_lock()
      && !session.get_state().is_stable()
    {
      let settled = self.settle_abandoned(&mut session)?;
      let _ = self.persist_index();
      return Ok(settled);
    }
    Ok(false)
  }
  /// The epoch a run scheduled now would carry.
  pub(crate) fn get_schedule_epoch(&self) -> u64 {
    self.schedule_epoch.load(Ordering::SeqCst)
  }
  fn begin_delivery(
    &self,
    session: &mut Session,
    operation: Operation,
    delivery: &mut DeferredDelivery,
    claimed: Option<EntryId>,
  ) -> Result<ExecutionControl, ApplicationError> {
    let control = self.begin_operation(session, operation)?;
    delivery.active = Some(operation);
    if operation == Operation::Run {
      delivery.ticket = None;
    }
    delivery.claimed = claimed;
    session.claim_deferred_input(claimed);
    Ok(control)
  }
  /// Registers an operation on the session the caller holds: resumed for a run, reported as
  /// running, and saved so.
  fn begin_operation(
    &self,
    session: &mut Session,
    operation: Operation,
  ) -> Result<ExecutionControl, ApplicationError> {
    let config = session.get_config().clone();
    crate::application::instructions::persist_agent_instructions(
      session,
      config,
      self.get_descriptor().tools,
    )?;
    if operation == Operation::Run {
      session.resume()?;
    }
    self.refresh_status(session);
    let control = ExecutionControl::new();
    *self.control.lock().unwrap() = Some(control.clone());
    self.status.lock().unwrap().begin_operation();
    if let Err(error) = self.persist_index() {
      *self.control.lock().unwrap() = None;
      self.refresh_status(session);
      return Err(error);
    }
    Ok(control)
  }
  async fn execute(
    self: Arc<Self>,
    provider: Arc<Provider>,
    mut session: OwnedMutexGuard<Session>,
    control: ExecutionControl,
    operation: Operation,
    user_started: bool,
  ) {
    let model = SwitchingModel::new(self.make_model(provider));
    let result = match operation {
      Operation::Run => {
        let boundary = SelectionBoundary { slot: &self, model: &model };
        let observe = |event: &_| self.observe(event);
        // A peer tool can schedule another run from within this run's poll stack.
        // Keep the large executor future off that nested scheduling stack.
        Box::pin(executor::run_with_boundary(
          &model,
          &mut session,
          &self.tools,
          &control,
          observe,
          boundary,
        ))
        .await
      }
      Operation::Compact => Box::pin(self.compact(&mut session, &model, &control)).await,
    };
    let mut delivery = self.delivery.lock().unwrap();
    let normal = matches!(&result, Ok(RunOutcome::Completed)) && !control.is_cancelled();
    let settled = self.finish_operation(&mut session, operation, result);
    session.claim_deferred_input(None);
    delivery.claimed = None;
    delivery.active = None;
    if operation == Operation::Run {
      if normal && settled {
        if user_started {
          delivery.paused = false;
        }
        if !delivery.paused {
          match session.first_deferred_input() {
            Ok(Some(_)) => {
              if let Some(app) = self.app.upgrade()
                && let Some(ticket) = delivery.issue()
              {
                self.schedule_for(&app, Scheduled::Deferred(ticket));
              }
            }
            Ok(None) => {}
            Err(error) => {
              delivery.pause();
              eprintln!("inspecting pending deferred input after settlement: {error}");
            }
          }
        }
      } else {
        delivery.pause();
        // Interrupt already invalidated earlier requests. A steer submitted *after* the stop
        // may be waiting for this owner to release the operation; don't revoke the new action.
        if !control.is_cancelled() {
          delivery.fresh_steers.clear();
        }
      }
    } else if operation == Operation::Compact && !normal && delivery.ticket.is_some() {
      // A failure must revoke a previously issued idle permit. Completed compact itself
      // grants nothing: only an actual fresh submit could already have issued that permit.
      delivery.pause();
    }
  }
  /// Compacts the context, with a pending selection applied first so the model that continues the
  /// session writes the summary.
  async fn compact(
    self: &Arc<Self>,
    session: &mut Session,
    model: &SwitchingModel,
    control: &ExecutionControl,
  ) -> Result<RunOutcome, SessionError> {
    let mut delivered = session.reader().get_history().len()?;
    let observe = &mut |event: &_| self.observe(event);
    match self.apply_selection(session, model, control, &mut delivered, observe).await? {
      BoundaryResult::Interrupted => {
        session.finish_run(RunOutcome::Interrupted)?;
        executor::deliver_new_events(session, &mut delivered, observe)?;
        Ok(RunOutcome::Interrupted)
      }
      _ => {
        executor::compaction::compact(model, session, control, |event| self.observe(event)).await
      }
    }
  }
  fn announce_failure(&self, ending: &serde_json::Value) {
    let descriptor = self.get_descriptor();
    let _ = self.global_events.send(json!({
      "type":"session_failed","id":descriptor.id,"parent_id":descriptor.parent_id,"name":descriptor.name,"ending":ending
    }));
  }
  /// Ends an operation: settles a session a failure left mid-step, reports the ending in the status
  /// and to live clients, and saves the model calls and the index record.
  fn finish_operation(
    &self,
    session: &mut Session,
    operation: Operation,
    result: Result<RunOutcome, SessionError>,
  ) -> bool {
    *self.control.lock().unwrap() = None;
    if result.is_err() && !session.get_state().is_stable() {
      let _ = session.settle_interrupted();
    }
    self.tools.clear_publications();
    let failed = !matches!(&result, Ok(RunOutcome::Completed | RunOutcome::Interrupted));
    let (ending, settlement) = {
      let descriptor = self.get_descriptor();
      // Hold the status publication lock through committing and announcing this state. A receipt
      // cannot clear it and then be followed by the same token from this live signal.
      let mut status = self.status.lock().unwrap();
      let settlement = if operation == Operation::Run {
        match session.settle_chat_run(ChatRunOutcome::from(&result)) {
          Ok(projection) => Some(projection),
          Err(error) => {
            eprintln!("chat run settlement: {error}");
            None
          }
        }
      } else {
        None
      };
      let mut ending = match result {
        Ok(outcome) => json!({"type":"operation_finished","outcome":web_outcome(&outcome)}),
        Err(error) => failed_operation(error.into()),
      };
      if let Some(projection) = settlement {
        ending["last_run"] = json!(projection.run);
      }
      let unseen = settlement.map_or(status.unseen_completion, |value| value.unseen);
      *status = SessionStatus::after_operation(session, ending.clone());
      status.unseen_completion = unseen;
      if let Some(projection) = settlement {
        // Make the list's lightweight projection visible before emitting the live edge. A
        // failed catalog write leaves a durable dirty row for repair, not another live edge.
        if let Err(error) = self.management.project_chat_run(&descriptor.id, projection) {
          eprintln!("chat run index: {error}");
        }
        let _ = self.global_events.send(json!({"type":"session_run_settled","id":descriptor.id,
          "name":descriptor.name,"parent_id":descriptor.parent_id,"last_run":projection.run,
          "unseen_completion":projection.unseen}));
      }
      (ending, settlement)
    };
    if failed {
      self.announce_failure(&ending);
    }
    self.descriptor.write().unwrap().stamp();
    let (descriptor, calls) = (self.get_descriptor(), self.reader.get_model_calls());
    if let Err(error) = crate::application::sampling::persist_model_calls(
      &self.management,
      &descriptor.id,
      &descriptor.provider,
      &calls,
    ) {
      eprintln!("call index: {error}");
    }
    match self.persist_index() {
      Ok(()) => {
        if let Some(run) = settlement
          && let Some(app) = self.app.upgrade()
          && let Err(error) = app.storage.ack_chat_run(Session::build_key(&descriptor.id), run)
        {
          eprintln!("acknowledging chat run projection: {error}");
        }
      }
      Err(error) => eprintln!("session index: {error}"),
    }
    let _ = self.events.send(ending);
    settlement.is_some()
  }
}

fn failed_operation(error: ApplicationError) -> serde_json::Value {
  json!({"type":"operation_failed","error":error.public_message(),
    "error_code":error.code(),"error_details":error.details})
}

// Enabled only in the distinct fault-injection binary, never in the capability-enabled candidate.
async fn deferred_test_gate(point: &str) {
  #[cfg(feature = "queued-delivery-test-faults")]
  if std::env::var("WISH_QUEUE_TEST_POINT").as_deref() == Ok(point)
    && let Some(path) = std::env::var_os("WISH_QUEUE_TEST_GATE")
  {
    let path = std::path::PathBuf::from(path);
    // A gate is single-use per test, so recovery isn't held again at the same point.
    let marker = path.with_extension("ready");
    if std::fs::OpenOptions::new().write(true).create_new(true).open(marker).is_ok() {
      let until = tokio::time::Instant::now() + std::time::Duration::from_secs(12);
      while !path.exists() && tokio::time::Instant::now() < until {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
      }
    }
  }
  let _ = point;
}
