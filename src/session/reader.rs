//! Read access to a session's stored lists, for the owner and for any other task.
use super::persistence::SessionRecord;
use super::statistics::ModelCallRecord;
use super::{
  Entry, EntryId, EventId, Generation, GenerationId, HistoryRecord, Session, SessionError,
  SessionEvent,
};
use crate::storage::{ListId, ReadList, Storage, StorageError};
use std::sync::Arc;

/// A cloneable, session-scoped reader. It never claims the running owner or changes the session,
/// so it can be kept while an executor owns the session, across generation switches, and after the
/// owner is gone. Each read is a transaction of its own and sees what was committed. It holds the
/// session's lists, which are fixed when the session is created; the header's other fields, such as
/// the state and which generation is active, are the owner's to read.
#[derive(Clone)]
pub struct SessionReader {
  pub(super) storage: Storage,
  pub(super) entries: ListId,
  pub(super) events: ListId,
  pub(super) history: ListId,
  generations: ListId,
  queue: ListId,
  model_calls: ListId,
}
pub struct GenerationStructure {
  pub generation: Arc<Generation>,
  pub count: u64,
  pub positions: Vec<u64>,
  pub entries: crate::storage::Page<Entry>,
}

/// A recent user or assistant entry, read without claiming a session owner.
pub struct RecentMessage {
  pub sequence: u64,
  pub role: String,
  pub recorded_at: u64,
  pub entry: Option<Arc<Entry>>,
}
impl SessionReader {
  pub fn recent_messages(
    storage: &Storage,
    id: &str,
    limit: usize,
  ) -> Result<Vec<RecentMessage>, SessionError> {
    if !(1..=1000).contains(&limit) {
      return Err(StorageError::InvalidRange.into());
    }
    let key = Session::build_key(id);
    storage.transaction(move |tx| {
      let record = tx.load_object::<SessionRecord>(&key)?;
      tx.recent_message_sequences(&record.history, limit)?
        .into_iter()
        .map(|(sequence, role, recorded_at)| {
          let entry = match tx
            .get_item::<HistoryRecord>(&record.history, sequence)?
            .as_deref()
            .map(|h| &h.item)
          {
            Some(super::HistoryItem::Message(id)) => {
              tx.get_item::<Entry>(&record.entries, id.0 as u64)?
            }
            _ => None,
          };
          Ok(RecentMessage { sequence, role, recorded_at, entry })
        })
        .collect()
    })
  }
  pub(super) fn new(storage: Storage, record: &SessionRecord) -> Self {
    Self {
      storage,
      entries: record.entries.clone(),
      events: record.events.clone(),
      history: record.history.clone(),
      generations: record.generations.clone(),
      queue: record.queue.clone(),
      model_calls: record.model_calls.clone(),
    }
  }
  /// One generation and its ordered entries from the same committed storage snapshot.
  pub fn generation_structure(
    &self,
    id: GenerationId,
    start: u64,
    limit: usize,
    kinds: Option<Vec<String>>,
    origin: Option<String>,
    descending: bool,
  ) -> Result<GenerationStructure, SessionError> {
    let reader = self.clone();
    self.storage.transaction(move |tx| {
      let generation = tx
        .get_item::<Generation>(&reader.generations, id.0 as u64)?
        .ok_or_else(|| StorageError::Corrupt("missing generation".into()))?;
      let count = tx.list_len::<EntryId>(&generation.entries)?;
      // In reverse order, the cursor is an exclusive upper bound on storage positions.
      // New entries at the end of an active generation cannot shift an in-flight page.
      let mut cursor = if descending && start == 0 { count } else { start.min(count) };
      let has_more = |cursor| if descending { cursor > 0 } else { cursor < count };
      let mut entries = Vec::new();
      let mut positions = Vec::new();
      while has_more(cursor) && entries.len() < limit {
        let position = if descending {
          cursor -= 1;
          cursor
        } else {
          let position = cursor;
          cursor += 1;
          position
        };
        if let Some(id) = tx.get_item::<EntryId>(&generation.entries, position)? {
          let entry = tx
            .get_item::<Entry>(&reader.entries, id.0 as u64)?
            .ok_or_else(|| StorageError::Corrupt("missing entry".into()))?;
          let message_type =
            crate::session::history::query::MessageType::of(&entry.message).structure_name();
          if kinds.as_ref().is_none_or(|kinds| kinds.iter().any(|kind| kind == message_type))
            && origin.as_ref().is_none_or(|origin| origin == entry.origin.as_str())
          {
            positions.push(position);
            entries.push(entry);
          }
        }
      }
      Ok(GenerationStructure {
        generation,
        count,
        positions,
        entries: crate::storage::Page {
          start,
          items: entries,
          end: cursor,
          next: has_more(cursor).then_some(cursor),
        },
      })
    })
  }
  pub fn get_history(&self) -> ReadList<HistoryRecord> {
    self.storage.open_list(&self.history)
  }
  pub fn get_entries(&self) -> ReadList<Entry> {
    self.storage.open_list(&self.entries)
  }
  pub fn get_events(&self) -> ReadList<SessionEvent> {
    self.storage.open_list(&self.events)
  }
  pub fn get_entry(&self, id: EntryId) -> Result<Option<Arc<Entry>>, SessionError> {
    Ok(self.get_entries().get(id.0 as u64)?)
  }
  pub fn get_event(&self, id: EventId) -> Result<Option<Arc<SessionEvent>>, SessionError> {
    Ok(self.get_events().get(id.0)?)
  }
  /// Fold over every `SessionEvent::Application` payload in history order using the history index,
  /// without populating the storage LRU cache.
  pub fn fold_application_events<S, E>(
    &self,
    mut state: S,
    mut fold: impl FnMut(&mut S, serde_json::Value) -> Result<(), E> + Send + 'static,
  ) -> Result<S, E>
  where
    S: Send + 'static,
    E: From<StorageError> + Send + 'static,
  {
    use crate::session::HistoryItem;
    let history = self.history.clone();
    let events = self.events.clone();
    self.storage.transaction(move |tx| {
      for seq in tx.event_sequences(&history, "Application")? {
        let Some(record) = tx.get_item_uncached::<HistoryRecord>(&history, seq)? else {
          continue;
        };
        let HistoryItem::Event(event_id) = record.item else { continue };
        let Some(event) = tx.get_item_uncached::<SessionEvent>(&events, event_id.0)? else {
          continue;
        };
        if let SessionEvent::Application(value) = event {
          fold(&mut state, value)?;
        }
      }
      Ok(state)
    })
  }
  pub fn get_generations(&self) -> ReadList<Generation> {
    self.storage.open_list(&self.generations)
  }
  pub fn get_generation(&self, id: GenerationId) -> Result<Arc<Generation>, SessionError> {
    Ok(
      self
        .get_generations()
        .get(id.0 as u64)?
        .ok_or_else(|| StorageError::Corrupt("missing generation".into()))?,
    )
  }
  /// The entries a generation's context holds, in order.
  pub fn get_generation_entry_ids(
    &self,
    id: GenerationId,
  ) -> Result<ReadList<EntryId>, SessionError> {
    Ok(self.storage.open_list(&self.get_generation(id)?.entries))
  }
  /// Every entry of a generation, in order.
  pub fn read_generation_entry_ids(&self, id: GenerationId) -> Result<Vec<EntryId>, SessionError> {
    Ok(self.get_generation_entry_ids(id)?.read_all()?.iter().map(|id| **id).collect())
  }
  pub fn get_model_calls(&self) -> ReadList<ModelCallRecord> {
    self.storage.open_list(&self.model_calls)
  }
  /// The input queue's log. Positions below the owner's queue head have been consumed.
  pub fn get_message_queue(&self) -> ReadList<EntryId> {
    self.storage.open_list(&self.queue)
  }
}

impl Session {
  /// Reads the session's lists; clone it for a task of its own.
  pub fn reader(&self) -> &SessionReader {
    &self.reader
  }
  pub fn get_active_generation(&self) -> Result<Arc<Generation>, SessionError> {
    self.reader.get_generation(self.record.active)
  }
  pub fn get_standby_generation(&self) -> Result<Arc<Generation>, SessionError> {
    self.reader.get_generation(self.record.standby)
  }
}
