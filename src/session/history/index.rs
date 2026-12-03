//! What the history index keeps of each record: the structured fields history is filtered by.
use super::query::{HistoryKind, MessageType};
use super::{Entry, Fact, HistoryRecord, SessionEvent};
use crate::{
  protocol::Message,
  session::SessionError,
  storage::{ListId, StorageError, Transaction, history_index::IndexRow},
};

/// Indexes `record`, about what `fact` holds, in the index of the history list `history`.
pub(in crate::session) fn index_record(
  store: &mut Transaction<'_>,
  history: &ListId,
  record: &HistoryRecord,
  fact: Fact<'_>,
) -> Result<(), SessionError> {
  let mut row = IndexRow {
    sequence: record.sequence,
    recorded_at: record.recorded_at.0,
    generation: record.generation.0 as u64,
    model_call: record.model_call_id.map(|id| id.0),
    metadata: "null".into(),
    ..Default::default()
  };
  match fact {
    Fact::Message(entry) => fill_message_fields(&mut row, entry)?,
    Fact::Event(_, event) => fill_event_fields(&mut row, event),
  }
  store.index_history_record(history, &row)?;
  Ok(())
}

fn fill_message_fields(row: &mut IndexRow, entry: &Entry) -> Result<(), SessionError> {
  row.item_kind = HistoryKind::Message.as_str();
  row.origin = Some(entry.origin.as_str());
  row.metadata = serde_json::to_string(entry.message.get_metadata()).map_err(StorageError::from)?;
  row.message_type = Some(MessageType::of(&entry.message).as_str());
  match &entry.message {
    Message::ToolUse { name, .. } | Message::ToolResult { name, .. } => {
      row.tool_name = Some(name.clone());
    }
    _ => {}
  }
  Ok(())
}

fn fill_event_fields(row: &mut IndexRow, event: &SessionEvent) {
  row.item_kind = HistoryKind::Event.as_str();
  row.event_type = Some(event.type_name());
  match event {
    SessionEvent::ToolStarted(call) | SessionEvent::ToolFinished { call, .. } => {
      row.tool_name = Some(call.name.clone())
    }
    _ => {}
  }
}
