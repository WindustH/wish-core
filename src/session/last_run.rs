//! The durable outcome of an application-owned run, independent of history retention.
use super::{ChatRunOutcome, LastRun};
use super::{RunOutcome, Session, SessionError, SessionEvent};
use crate::storage::RunProjection;

impl From<&Result<RunOutcome, SessionError>> for ChatRunOutcome {
  fn from(result: &Result<RunOutcome, SessionError>) -> Self {
    match result {
      Ok(RunOutcome::Completed) => Self::Completed,
      Ok(RunOutcome::Interrupted) => Self::Interrupted,
      _ => Self::Failed,
    }
  }
}

impl Session {
  pub fn last_run(&self) -> Option<LastRun> {
    self.record.last_run
  }

  /// Called only by the owner after the whole admitted chat operation returns. An unfinished
  /// application operation is never reconstructed from engine machine events after a crash.
  pub fn settle_chat_run<T: RunProjection>(
    &mut self,
    outcome: ChatRunOutcome,
    project: impl FnOnce(LastRun) -> T + Send + 'static,
  ) -> Result<T, SessionError> {
    self.update_with_durability(true, move |tx| {
      let (_, sequence) =
        tx.record_event_with_sequence(SessionEvent::ChatRunSettled { outcome })?;
      let run = LastRun { sequence, outcome };
      tx.record.last_run = Some(run);
      let projection = project(run);
      if projection.revision().0 != sequence {
        return Err(crate::storage::StorageError::InvalidRange.into());
      }
      tx.store.stage_chat_run_projection(tx.key, &projection)?;
      Ok(projection)
    })
  }
}
