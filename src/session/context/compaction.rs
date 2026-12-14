mod reuse;
mod tokens;
mod translation;
mod upstream;

use crate::protocol::Message;
use crate::session::{EntryId, EntryOrigin, GenerationId, Session, SessionError, SessionEvent};
use crate::session::{SessionState, statistics::CallObservation};
pub use tokens::{TokenEstimator, TokenMeasurement, TokenMeasurementSource};

/// Persisted host budgets. The default executor does not interpret them.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CompactionConfig {
  pub trigger_tokens: u64,
  pub target_tokens: u64,
  /// Prepare another standby summary once this much unprocessed context has accumulated.
  pub segment_tokens: u64,
  #[serde(default)]
  pub estimator: TokenEstimator,
}
impl CompactionConfig {
  pub(in crate::session) fn validate(&self) -> Result<(), SessionError> {
    if self.target_tokens == 0
      || self.target_tokens >= self.trigger_tokens
      || self.segment_tokens == 0
    {
      return Err(SessionError::InvalidCompaction(
        "require 0 < target_tokens < trigger_tokens and segment_tokens > 0".into(),
      ));
    }
    if !self.estimator.bytes_per_token.is_finite() || self.estimator.bytes_per_token <= 0.0 {
      return Err(SessionError::InvalidCompaction(
        "bytes_per_token must be finite and positive".into(),
      ));
    }
    Ok(())
  }
}
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub enum CompactionReason {
  Usage,
  ContextRejected,
  Manual,
}

/// Compatibility publication for hosts retaining the original history schema. The annotation
/// function must be pure and nonblocking: only the transaction knows the final event sequence.
pub struct ContextChange {
  pub measurement: TokenMeasurement,
  pub reason: CompactionReason,
  pub annotate: fn(Option<Message>, u64, GenerationId, GenerationId) -> Message,
}
impl ContextChange {
  fn annotation(
    &self,
    existing: Option<Message>,
    seq: u64,
    previous: GenerationId,
    active: GenerationId,
  ) -> Result<Message, SessionError> {
    let m = (self.annotate)(existing, seq, previous, active);
    if !matches!(m, Message::User { .. } | Message::Developer { .. }) || m.is_fixed_instruction() {
      return Err(SessionError::InvalidInput);
    }
    Ok(m)
  }
}
impl Session {
  /// Appends a standby summary of the span `start..end` of the active generation, which must still
  /// be `expected_active`. The first summary of a standby starts it anew, over the active prefix
  /// before the span; each later one continues where the one before it ended.
  pub fn append_standby_summary(
    &mut self,
    expected_active: GenerationId,
    start: u64,
    end: u64,
    summary: Message,
    observation: CallObservation,
    input_entry_count: u64,
  ) -> Result<(), SessionError> {
    self.update(move |transaction| {
      if !matches!(summary, Message::User { .. }) {
        return Err(SessionError::InvalidInput);
      }
      let active = transaction.load_generation(transaction.record.active)?;
      if active.id != expected_active {
        return Err(SessionError::StaleGeneration);
      }
      let mut standby = transaction.load_generation(transaction.record.standby)?;
      let expected = standby.summarized_end(&active).unwrap_or(active.compaction_cursor.max(start));
      if start != expected
        || end <= start
        || end > input_entry_count
        || input_entry_count > transaction.store.list_len::<EntryId>(&active.entries)?
      {
        return Err(SessionError::StaleGeneration);
      }
      if standby.source.is_none() {
        transaction.replace_entries(&mut standby)?;
        if start > 0 {
          let prefix =
            transaction.store.read_page::<EntryId>(&active.entries, 0, start as usize)?;
          let ids: Vec<_> = prefix.items.iter().map(|id| **id).collect();
          transaction.store.append_items(&standby.entries, &ids)?;
        }
      }
      // The summary and its event belong to the summary's own call, not to the conversation
      // call that may be running beside it.
      let call = transaction.record_completed_compaction_call(observation, input_entry_count)?;
      transaction.with_model_call(call, |transaction| {
        let entry = transaction.store_entry(summary, EntryOrigin::Summary)?;
        transaction.store.append_item(&standby.entries, &entry)?;
        standby.source = Some((active.id, end));
        standby.compaction_cursor = transaction.store.list_len::<EntryId>(&standby.entries)?;
        transaction.save_generation(&standby)?;
        transaction.record_event(SessionEvent::CompactionSummary {
          generation: expected_active,
          source_start: start,
          source_end: end,
          entry,
        })?;
        Ok(())
      })
    })
  }
  /// Commits a local cutover: the standby becomes the active generation holding `entries`, which
  /// are validated and measured already, with its first unsummarized position; a new standby
  /// starts from the entries before it.
  pub fn commit_local_compaction(
    &mut self,
    candidate: super::Context,
    compaction_cursor: u64,
    removed: u64,
    change: ContextChange,
  ) -> Result<(), SessionError> {
    if !matches!(self.get_state(), SessionState::Compacting { .. }) {
      return Err(SessionError::UnexpectedPhase);
    }
    let (expected_active, entries) = candidate.stored_candidate(self)?;
    if compaction_cursor > entries.len() as u64 {
      return Err(SessionError::StaleGeneration);
    }
    self.update(move |transaction| {
      if transaction.record.active != expected_active {
        return Err(SessionError::StaleGeneration);
      }
      let mut standby = transaction.load_generation(transaction.record.standby)?;
      transaction.replace_entries(&mut standby)?;
      transaction.store.append_items(&standby.entries, &entries)?;
      standby.compaction_cursor = compaction_cursor;
      transaction.save_generation(&standby)?;
      let previous = transaction.promote_standby()?;
      // Activation can replace generation-floor instructions and adjust the cursor. Seed
      // the next standby from the committed coordinates, not from the pre-activation list.
      let active = transaction.load_generation(standby.id)?;
      let cursor = active.compaction_cursor;
      if cursor == 0 {
        transaction.append_standby(&[], 0, None)?;
      } else {
        let prefix = transaction.store.read_page::<EntryId>(&active.entries, 0, cursor as usize)?;
        let seed: Vec<_> = prefix.items.iter().map(|id| **id).collect();
        transaction.append_standby(&seed, cursor, Some((active.id, cursor)))?;
      }
      let compaction_seq =
        transaction.store.list_len::<crate::session::HistoryRecord>(&transaction.record.history)?;
      transaction.record_event(SessionEvent::ContextCompacted {
        previous,
        active: standby.id,
        reason: change.reason,
        removed_entries: removed,
        measurement: change.measurement,
      })?;
      let mut active = transaction.load_generation(standby.id)?;
      let active_ids = transaction.store.read_from::<EntryId>(&active.entries, 0)?;
      let mut summary_pos = None;
      for (pos, id) in active_ids.iter().enumerate().take(active.compaction_cursor as usize) {
        let entry = transaction.load_entry(**id)?;
        if entry.origin == EntryOrigin::Summary {
          summary_pos = Some((pos, entry.message.clone()));
        }
      }
      if let Some((pos, message)) = summary_pos {
        let message = change.annotation(Some(message), compaction_seq, previous, active.id)?;
        let annotated = transaction.store_entry(message, EntryOrigin::Summary)?;
        transaction.store.set_item::<EntryId>(&active.entries, pos as u64, &annotated)?;
        let next_standby = transaction.load_generation(transaction.record.standby)?;
        if (pos as u64) < transaction.store.list_len::<EntryId>(&next_standby.entries)? {
          transaction.store.set_item::<EntryId>(&next_standby.entries, pos as u64, &annotated)?;
        }
      } else {
        let mut fixed = 0usize;
        for id in &active_ids {
          if transaction.load_entry(**id)?.message.is_fixed_instruction() {
            fixed += 1;
          } else {
            break;
          }
        }
        let notice = change.annotation(None, compaction_seq, previous, active.id)?;
        let notice_entry = transaction.store_entry(notice, EntryOrigin::Summary)?;
        let mut updated: Vec<EntryId> = active_ids.iter().map(|id| **id).collect();
        updated.insert(fixed, notice_entry);
        let new_list = transaction.allocate_list::<EntryId>()?;
        transaction.store.append_items(&new_list, &updated)?;
        let old_list = std::mem::replace(&mut active.entries, new_list);
        transaction.store.delete_list::<EntryId>(&old_list)?;
        if active.compaction_cursor >= fixed as u64 {
          active.compaction_cursor += 1;
        }
        transaction.save_generation(&active)?;
        let mut next_standby = transaction.load_generation(transaction.record.standby)?;
        transaction.replace_entries(&mut next_standby)?;
        let seed_len = active.compaction_cursor as usize;
        transaction.store.append_items(&next_standby.entries, &updated[..seed_len])?;
        next_standby.compaction_cursor = active.compaction_cursor;
        next_standby.source =
          (active.compaction_cursor > 0).then_some((active.id, active.compaction_cursor));
        transaction.save_generation(&next_standby)?;
      }
      Ok(())
    })
  }
}
