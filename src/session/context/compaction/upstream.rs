use super::ContextChange;
use crate::{
  protocol::Message,
  session::{
    ContextSnapshot, EntryId, EntryOrigin, GenerationStatus, Session, SessionError, SessionEvent,
    SessionState,
  },
};

impl Session {
  /// Append a fresh active generation directly. The standby is not used or seeded by this path.
  pub fn commit_upstream_compaction(
    &mut self,
    base: &ContextSnapshot,
    body: Vec<Message>,
    continuation: Message,
    change: ContextChange,
  ) -> Result<(), SessionError> {
    if !matches!(self.get_state(), SessionState::Compacting { .. }) {
      return Err(SessionError::UnexpectedPhase);
    }
    if body.is_empty() || !body.iter().all(|m| matches!(m, Message::UpstreamCompaction { .. })) {
      return Err(SessionError::InvalidInput);
    }
    if !base.is_active_capture() {
      return Err(SessionError::StaleGeneration);
    }
    base.check_owner(self)?;
    let expected_active = base.generation();
    let prefix = base.entries()[..base.fixed_prefix_len()].to_vec();
    self.update(move |transaction| {
      let active = transaction.load_generation(transaction.record.active)?;
      if active.id != expected_active {
        return Err(SessionError::StaleGeneration);
      }
      let original_count = transaction.store.list_len::<EntryId>(&active.entries)?;
      let list = transaction.allocate_list::<EntryId>()?;
      transaction.store.append_items(&list, &prefix)?;
      for message in body {
        let entry = transaction.store_entry(message, EntryOrigin::Summary)?;
        transaction.store.append_item(&list, &entry)?;
      }
      let compaction_cursor = transaction.store.list_len::<EntryId>(&list)?;
      let id =
        transaction.append_generation(GenerationStatus::Active, list, compaction_cursor, None)?;
      transaction.switch_active(id)?;
      // A session may previously have used local summaries. Keep its existing standby handle,
      // but discard those context references so a later local run starts from the new generation.
      let standby = transaction.load_generation(transaction.record.standby)?;
      if standby.source.is_some() || transaction.store.list_len::<EntryId>(&standby.entries)? != 0 {
        transaction.reset_standby()?;
      }
      let compaction_seq =
        transaction.store.list_len::<crate::session::HistoryRecord>(&transaction.record.history)?;
      transaction.record_event(SessionEvent::ContextCompacted {
        previous: active.id,
        active: id,
        reason: change.reason,
        removed_entries: original_count - prefix.len() as u64,
        measurement: change.measurement,
      })?;
      let continuation = change.annotation(Some(continuation), compaction_seq, active.id, id)?;
      let active_gen = transaction.load_generation(id)?;
      let entry = transaction.store_entry(continuation, EntryOrigin::Summary)?;
      transaction.store.append_item(&active_gen.entries, &entry)?;
      Ok(())
    })
  }
}
