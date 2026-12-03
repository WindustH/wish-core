//! The final result of an application-owned chat loop, independent of history retention.
use super::{
  ChatRunOutcome, LastRun, RunOutcome, Session, SessionError, SessionEvent, UnseenCompletion,
};
use crate::storage::chat_run_projection::ChatRunProjection;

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
  pub(crate) fn settle_chat_run(
    &mut self,
    outcome: ChatRunOutcome,
  ) -> Result<ChatRunProjection, SessionError> {
    self.update_with_durability(true, move |tx| {
      let (_, sequence) =
        tx.record_event_with_sequence(SessionEvent::ChatRunSettled { outcome })?;
      let run = LastRun { sequence, outcome };
      tx.record.last_run = Some(run);
      let unseen = (outcome == ChatRunOutcome::Completed)
        .then(|| UnseenCompletion { sequence, token: uuid::Uuid::new_v4() });
      let projection = ChatRunProjection { run, unseen };
      tx.store.stage_chat_run_projection(tx.key, projection)?;
      Ok(projection)
    })
  }
}
