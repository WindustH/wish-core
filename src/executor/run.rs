//! Execute one indivisible model call or tool batch, or drive the default loop.
use super::{
  ExecutionControl,
  model::{self, ContinuationBudget, ModelCaller, ModelResult},
  observe::deliver_new_events,
  tool::{self, ToolExecutor},
};
use crate::protocol::StopReason;
use crate::session::{
  RunOutcome, Session, SessionAction, SessionError, SessionEvent, SessionState, TokenEstimator,
};
use futures_util::future::{Either, select};
use std::{
  future::Future,
  pin::{Pin, pin},
};

/// Drive a session until idle or suspended. Resume a suspended session explicitly before calling.
/// Observers receive events from this invocation. Stream events are delivered immediately and
/// ephemeral; other events are recorded before delivery. History retains finalized messages.
/// Signal cancellation and await completion; dropping this future during I/O leaves an active
/// state that rejects another run rather than silently repeating potentially effective work.
pub async fn run(
  model_caller: &impl ModelCaller,
  session: &mut Session,
  tool_executor: &impl ToolExecutor,
  control: &ExecutionControl,
  observe: impl FnMut(&SessionEvent) + Send,
) -> Result<RunOutcome, SessionError> {
  run_with_boundary(model_caller, session, tool_executor, control, observe, NoBoundary).await
}

/// What applying a [`RunBoundary`] did.
pub enum BoundaryResult {
  Unchanged,
  /// The configuration changed; invalidate any work prepared for the old settings.
  Changed,
  /// The run was interrupted meanwhile, and finishes as `Interrupted`.
  Interrupted,
}

/// Application-owned configuration changes, applied only at a run's stable action boundaries.
pub trait RunBoundary: Send {
  /// Applies pending changes before the run's next action. `delivered` - how much of the history
  /// the observer has had - and the observer let a long change publish its own events before it
  /// awaits I/O.
  fn apply(
    &mut self,
    session: &mut Session,
    control: &ExecutionControl,
    delivered: &mut u64,
    observe: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> impl std::future::Future<Output = Result<BoundaryResult, SessionError>> + Send;
}
pub struct NoBoundary;
impl RunBoundary for NoBoundary {
  async fn apply(
    &mut self,
    _session: &mut Session,
    _control: &ExecutionControl,
    _delivered: &mut u64,
    _observe: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> Result<BoundaryResult, SessionError> {
    Ok(BoundaryResult::Unchanged)
  }
}

/// [`run`], with `boundary` applied at every stable action boundary, the first included, so the
/// model call or tool batch under way always finishes first.
pub async fn run_with_boundary(
  model_caller: &impl ModelCaller,
  session: &mut Session,
  tool_executor: &impl ToolExecutor,
  control: &ExecutionControl,
  mut observe: impl FnMut(&SessionEvent) + Send,
  boundary: impl RunBoundary,
) -> Result<RunOutcome, SessionError> {
  session.require_stable()?;
  if matches!(session.get_state(), SessionState::Suspended { .. }) {
    return Err(SessionError::Suspended);
  }
  run_scoped(session, control, async |session, control| {
    run_session(model_caller, session, tool_executor, control, &mut observe, boundary).await
  })
  .await
}

/// Runs `body` as a run of the session, on a child of `control`: the caller's cancellation reaches
/// it, and `body` is still awaited then, so it settles what it started. The child is cancelled
/// however this ends, a dropped future included, so work scoped to the run ends with it.
pub async fn run_scoped<T>(
  session: &mut Session,
  control: &ExecutionControl,
  body: impl AsyncFnOnce(&mut Session, &ExecutionControl) -> T,
) -> T {
  let scoped = control.child();
  let _cancel = scoped.cancel_on_drop();
  body(session, &scoped).await
}

/// No model or tool work is left borrowed when a step returns. A rejected request has
/// already been recorded; only a caller that can change the context should try again.
#[derive(Debug)]
pub enum StepOutcome {
  Model,
  Tools,
  ContextRejected,
  Finished(RunOutcome),
}

/// Optional, independently cancellable work polled in the foreground task. No detached
/// tasks: the core always awaits the entire foreground action, including started tools.
/// The application may keep an unfinished future across steps. A completed output must
/// be removed in `settle` before it is polled again.
pub trait Companion: Send {
  type Output: Send;
  fn start(
    &mut self,
    session: &mut Session,
    delivered: &mut u64,
    observe: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> impl Future<Output = Result<(), SessionError>> + Send;
  fn pending(&mut self) -> Option<Pin<&mut (dyn Future<Output = Self::Output> + Send + '_)>>;
  fn settle(
    &mut self,
    result: Self::Output,
    session: &mut Session,
    delivered: &mut u64,
    observe: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> Result<(), SessionError>;
}
impl Companion for () {
  type Output = std::convert::Infallible;
  async fn start(
    &mut self,
    _: &mut Session,
    _: &mut u64,
    _: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> Result<(), SessionError> {
    Ok(())
  }
  fn pending(&mut self) -> Option<Pin<&mut (dyn Future<Output = Self::Output> + Send + '_)>> {
    None
  }
  fn settle(
    &mut self,
    never: Self::Output,
    _: &mut Session,
    _: &mut u64,
    _: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> Result<(), SessionError> {
    match never {}
  }
}
async fn beside<T, S: Companion>(
  side: &mut S,
  work: impl Future<Output = T>,
) -> (T, Option<S::Output>) {
  let Some(pending) = side.pending() else { return (work.await, None) };
  let mut work = pin!(work);
  match select(pending, work.as_mut()).await {
    Either::Left((completed, _)) => (work.await, Some(completed)),
    Either::Right((output, _)) => (output, None),
  }
}

/// State shared by consecutive actions. The event cursor only advances after delivery.
pub struct Steps {
  pub delivered: u64,
  pub estimator: Option<TokenEstimator>,
}
impl Steps {
  pub fn new(session: &Session) -> Result<Self, SessionError> {
    session.require_stable()?;
    if matches!(session.get_state(), SessionState::Suspended { .. }) {
      return Err(SessionError::Suspended);
    }
    Ok(Self { delivered: session.reader().get_history().len()?, estimator: None })
  }
  /// Observe queued input without consuming it. The host may replace the context at
  /// this boundary; admission of the actual input still happens in the next step.
  pub fn collect(
    &mut self,
    session: &mut Session,
    observe: &mut impl FnMut(&SessionEvent),
  ) -> Result<(), SessionError> {
    session.collect_inputs()?;
    deliver_new_events(session, &mut self.delivered, observe)
  }
  /// Execute one state-machine action. Call `collect` before stepping an idle session.
  /// Use `&mut ()` when no companion is required. Never race this future against cancellation.
  pub async fn step(
    &mut self,
    model_caller: &impl ModelCaller,
    session: &mut Session,
    tool_executor: &impl ToolExecutor,
    control: &ExecutionControl,
    observe: &mut (impl FnMut(&SessionEvent) + Send),
    side: &mut impl Companion,
  ) -> Result<StepOutcome, SessionError> {
    let delivered = &mut self.delivered;
    if control.is_cancelled() && matches!(session.get_state(), SessionState::Ready { .. }) {
      session.finish_run(RunOutcome::Interrupted)?;
    }
    let action = session.advance()?;
    deliver_new_events(session, delivered, observe)?;
    match action {
      SessionAction::Finished(outcome) => Ok(StepOutcome::Finished(outcome)),
      SessionAction::CallModel(request) => {
        side.start(session, delivered, observe).await?;
        let estimator = self.estimator;
        let calling = model::execute_model(
          model_caller,
          &request,
          control,
          Some(session.active_generation_id()),
          estimator,
          ContinuationBudget::Conversation,
          observe,
        );
        let ((result, observation), completed) = beside(side, calling).await;
        // Input queued during the call.
        deliver_new_events(session, delivered, observe)?;
        if let Some(completed) = completed {
          side.settle(completed, session, delivered, observe)?;
        }
        let context_rejected = match &result {
          ModelResult::Complete(response, _) => {
            response.stop_reason == StopReason::ContextLengthExceeded
          }
          ModelResult::Failed(outcome) => outcome.is_context_length_exceeded(),
          ModelResult::Interrupted(_) => false,
        };
        match result {
          ModelResult::Complete(response, single) => {
            let checkpoint = single.then(|| model_caller.checkpoint(&response.messages)).flatten();
            if session.accept_response(response, observation)?
              && let Some(commit) = checkpoint
            {
              commit();
            }
          }
          ModelResult::Interrupted(partial) => session.accept_interruption(partial, observation)?,
          ModelResult::Failed(outcome) => session.fail_model_call(outcome, observation)?,
        }
        Ok(if context_rejected { StepOutcome::ContextRejected } else { StepOutcome::Model })
      }
      SessionAction::ExecuteTools(calls) => {
        side.start(session, delivered, observe).await?;
        let executing =
          tool::execute_tools(tool_executor, session, &calls, control, delivered, observe);
        let (executed, completed) = beside(side, executing).await;
        executed?;
        if let Some(completed) = completed {
          side.settle(completed, session, delivered, observe)?;
        }
        session.complete_tools()?;
        Ok(StepOutcome::Tools)
      }
    }
  }
}
async fn run_session(
  model_caller: &impl ModelCaller,
  session: &mut Session,
  tool_executor: &impl ToolExecutor,
  control: &ExecutionControl,
  mut observe: impl FnMut(&SessionEvent) + Send,
  mut boundary: impl RunBoundary,
) -> Result<RunOutcome, SessionError> {
  let mut steps = Steps::new(session)?;
  loop {
    if session.get_state().is_stable()
      && matches!(
        boundary.apply(session, control, &mut steps.delivered, &mut observe).await?,
        BoundaryResult::Interrupted
      )
    {
      session.finish_run(RunOutcome::Interrupted)?;
      deliver_new_events(session, &mut steps.delivered, &mut observe)?;
      return Ok(RunOutcome::Interrupted);
    }
    steps.collect(session, &mut observe)?;
    if let StepOutcome::Finished(outcome) =
      steps.step(model_caller, session, tool_executor, control, &mut observe, &mut ()).await?
    {
      return Ok(outcome);
    }
  }
}
