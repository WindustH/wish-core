mod tokens;
mod translation;
mod upstream;

use crate::protocol::Message;
use crate::session::statistics::ModelCallId;
use crate::session::{EntryId, EntryOrigin, GenerationId, Session, SessionError, SessionEvent};
pub use tokens::{TokenEstimator, TokenMeasurement, TokenMeasurementSource};

/// Explicit token budgets; absence from SessionConfig disables automatic compaction.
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

impl Session {
  /// Appends a standby summary of the span `start..end` of the active generation, which must still
  /// be `expected_active`. The first summary of a standby starts it anew, over the active prefix
  /// before the span; each later one continues where the one before it ended.
  pub(crate) fn append_standby_summary(
    &mut self,
    expected_active: GenerationId,
    start: u64,
    end: u64,
    summary: Message,
    call: ModelCallId,
  ) -> Result<(), SessionError> {
    self.update(move |transaction| {
      let active = transaction.load_generation(transaction.record.active)?;
      if active.id != expected_active {
        return Err(SessionError::StaleGeneration);
      }
      let mut standby = transaction.load_generation(transaction.record.standby)?;
      let expected = standby.summarized_end(&active).unwrap_or(active.compaction_cursor.max(start));
      if start != expected
        || end <= start
        || end > transaction.store.list_len::<EntryId>(&active.entries)?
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
  pub(crate) fn commit_local_compaction(
    &mut self,
    expected_active: GenerationId,
    entries: Vec<EntryId>,
    compaction_cursor: u64,
    removed: u64,
    measurement: TokenMeasurement,
    reason: CompactionReason,
  ) -> Result<(), SessionError> {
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
        reason,
        removed_entries: removed,
        measurement,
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
      if let Some((pos, mut message)) = summary_pos {
        append_compaction_marker(&mut message, compaction_seq, previous, active.id);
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
        let notice = Message::Developer {
          metadata: serde_json::json!({
            "source": "wish_compaction_notice",
            "compaction_sequence": compaction_seq,
            "previous_generation": previous.0,
            "active_generation": active.id.0,
          }),
          fixed: Some(false),
          content: vec![crate::protocol::ContentBlock::Text {
            text: compaction_marker_text(compaction_seq, previous, active.id),
          }],
        };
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

pub(super) fn compaction_marker_text(
  compaction_seq: u64,
  previous: GenerationId,
  active: GenerationId,
) -> String {
  format!(
    "[Context compacted at history #{compaction_seq}, generation {} -> {}. Earlier messages remain available via history.]",
    previous.0, active.0
  )
}

pub(super) fn append_compaction_marker(
  message: &mut Message,
  compaction_seq: u64,
  previous: GenerationId,
  active: GenerationId,
) {
  use crate::protocol::ContentBlock;
  let note = compaction_marker_text(compaction_seq, previous, active);
  match message {
    Message::User { content, .. } | Message::Developer { content, .. } => {
      if let Some(ContentBlock::Text { text }) = content.last_mut() {
        if !text.is_empty() {
          text.push_str("\n\n");
        }
        text.push_str(&note);
      } else {
        content.push(ContentBlock::Text { text: note });
      }
    }
    _ => {}
  }
}
