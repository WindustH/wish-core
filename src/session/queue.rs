//! Durable input: the queue senders append to, reordering and cancelling what waits in it, and its
//! consumption into the active context at a stable boundary.
use super::context::is_input;
use super::history::Fact;
use super::persistence::{SessionRecord, SessionTransaction};
use super::{
  Entry, EntryId, EventId, InputMode, Session, SessionError, SessionEvent, SessionState,
};
use crate::{
  protocol::Message,
  storage::{Storage, StorageError, StoredValue, Transaction},
};
use serde_json::Value;
use std::sync::{
  Arc, Mutex,
  atomic::{AtomicU64, Ordering},
};
use tokio::sync::watch;
use uuid::Uuid;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct InputReceipt {
  digest: String,
  entry: EntryId,
}
impl StoredValue for InputReceipt {
  const KIND: &'static str = "wish_core::session::queue::InputReceipt";
}

fn read_receipt(
  store: &mut Transaction<'_>,
  name: &str,
  digest: &str,
) -> Result<Option<EntryId>, SessionError> {
  match store.load_object::<InputReceipt>(name) {
    Ok(receipt) if receipt.digest == digest => Ok(Some(receipt.entry)),
    Ok(_) => Err(SessionError::InputRequestConflict),
    Err(StorageError::NotFound(_)) => Ok(None),
    Err(error) => Err(error.into()),
  }
}

/// A durable input handle usable while the runner owns the session, and after it is gone. Sending
/// commits the entry, queue reference and history event together; it never interrupts or changes a
/// running phase. A sender never changes the session record (see [`SessionSender::transact`]).
#[derive(Clone)]
pub struct SessionSender {
  pub(super) storage: Storage,
  pub(super) key: String,
  arrivals: InputArrivals,
  pub(super) queue_size: Arc<QueueSize>,
}
impl SessionSender {
  /// Freeze side-channel input and events while an idle owner packages its lists.
  pub(crate) fn freeze_publication(&self) -> Result<std::sync::MutexGuard<'_, ()>, SessionError> {
    self.queue_size.mutation.lock().map_err(|_| {
      crate::storage::StorageError::Corrupt("queue publication lock poisoned".into()).into()
    })
  }
  /// Last committed queue length, available without a database round trip.
  pub(crate) fn first_deferred_input(&self) -> Result<Option<EntryId>, SessionError> {
    self.transact(|tx| first_deferred(tx.store, tx.record))
  }
  pub fn queued_total(&self) -> u64 {
    self.queue_size.total.load(Ordering::Acquire)
  }
  /// Appends `message` to the queue, where the next run collects it.
  pub fn enqueue_message(&self, message: Message) -> Result<EntryId, SessionError> {
    self.enqueue_input(message, InputMode::Steer, None).map(|(entry, _)| entry)
  }
  pub(crate) fn input_receipt(
    &self,
    id: Uuid,
    digest: String,
  ) -> Result<Option<EntryId>, SessionError> {
    let name = format!("{}/input-receipts/{id}", self.key);
    self.storage.rehearse(move |store| read_receipt(store, &name, &digest))
  }
  pub(crate) fn enqueue_input(
    &self,
    message: Message,
    mode: InputMode,
    request: Option<(Uuid, String)>,
  ) -> Result<(EntryId, bool), SessionError> {
    if !is_input(&message) {
      return Err(SessionError::InvalidInput);
    }
    let (entry, appended) = self.transact(move |transaction| {
      let Some((id, digest)) = request else {
        return Ok((transaction.append_input(message, mode)?, true));
      };
      let name = format!("{}/input-receipts/{id}", transaction.key);
      if let Some(entry) = read_receipt(transaction.store, &name, &digest)? {
        return Ok((entry, false));
      }
      let entry = transaction.append_input(message, mode)?;
      transaction.store.create_object(&name, &InputReceipt { digest, entry })?;
      Ok((entry, true))
    })?;
    if appended && mode.is_steer() {
      self.arrivals.announce();
    }
    Ok((entry, appended))
  }
  /// Records a note of the application's in the session's history, beside whatever runs.
  pub fn record_application_event(&self, value: Value) -> Result<EventId, SessionError> {
    self.transact(move |transaction| transaction.record_event(SessionEvent::Application(value)))
  }
  /// Commit a background completion and its queued model input together. A crash cannot leave
  /// a finished marker without the corresponding delivery. No session header is changed.
  pub fn record_application_input(
    &self,
    event: Value,
    message: Message,
  ) -> Result<EntryId, SessionError> {
    if !is_input(&message) {
      return Err(SessionError::InvalidInput);
    }
    let entry = self.transact(move |tx| {
      tx.record_event(SessionEvent::Application(event))?;
      tx.append_input(message, InputMode::Steer)
    })?;
    self.arrivals.announce();
    Ok(entry)
  }
  /// Append a notice now; replace its managed initial instruction only at a generation boundary.
  pub fn enqueue_instruction_update(
    &self,
    source: String,
    text: String,
    notice: String,
  ) -> Result<EntryId, SessionError> {
    self.enqueue_message(Message::System {
      metadata: serde_json::json!({"next_generation_instruction":{"source":source,"text":text}}),
      content: vec![crate::protocol::ContentBlock::Text { text: notice }],
    })
  }
  /// Move a pending input before another pending input, or to the end.
  /// Validation and writes share one transaction with enqueue/consume/cancel.
  pub fn move_queued_input(
    &self,
    entry: EntryId,
    before: Option<EntryId>,
  ) -> Result<(), SessionError> {
    self.transact(move |transaction| {
      let queue = transaction.record.queue.clone();
      let head = transaction.record.queue_head;
      let original: Vec<EntryId> =
        transaction.store.read_from::<EntryId>(&queue, head)?.iter().map(|id| **id).collect();
      let source =
        original.iter().position(|id| *id == entry).ok_or(SessionError::InvalidEntry(entry))?;
      if let Some(target) = before
        && !original.contains(&target)
      {
        return Err(SessionError::InvalidEntry(target));
      }
      if before == Some(entry) {
        return Ok(());
      }
      let mut pending = original.clone();
      pending.remove(source);
      let destination = before
        .and_then(|target| pending.iter().position(|id| *id == target))
        .unwrap_or(pending.len());
      pending.insert(destination, entry);
      if pending == original {
        return Ok(());
      }
      for (offset, id) in pending.iter().enumerate() {
        if *id != original[offset] {
          transaction.store.set_item(&queue, head + offset as u64, id)?;
        }
      }
      transaction.record_event(SessionEvent::InputMoved { entry, before })?;
      Ok(())
    })
  }
  /// Atomically remove a pending input, including while a model or tool is running.
  /// A consumed entry cannot be removed; its original content always remains stored.
  pub fn cancel_queued_input(&self, entry: EntryId) -> Result<(), SessionError> {
    self.transact(move |transaction| {
      let queue = transaction.record.queue.clone();
      let head = transaction.record.queue_head;
      let pending = transaction.store.read_from::<EntryId>(&queue, head)?;
      let offset =
        pending.iter().position(|id| **id == entry).ok_or(SessionError::InvalidEntry(entry))?;
      transaction.store.remove_item::<EntryId>(&queue, head + offset as u64)?;
      transaction.record_event(SessionEvent::InputCancelled { entry })?;
      Ok(())
    })
  }
}

/// Tells the owner's executor that input was queued. The queue stays the durable record; this only
/// wakes an executor that waits on background work, so it can collect the input at once.
#[derive(Clone)]
pub(super) struct InputArrivals(watch::Sender<()>);
impl Default for InputArrivals {
  fn default() -> Self {
    Self(watch::channel(()).0)
  }
}
impl InputArrivals {
  fn announce(&self) {
    self.0.send_replace(());
  }
}

impl Session {
  /// Positions below this have been consumed; the queue log stays addressable.
  pub fn get_queue_head(&self) -> u64 {
    self.record.queue_head
  }
  pub fn create_sender(&self) -> SessionSender {
    SessionSender {
      storage: self.storage.clone(),
      key: self.key.clone(),
      arrivals: self.arrivals.clone(),
      queue_size: self.queue_size.clone(),
    }
  }
  /// Watches for input queued through this owner's senders from now on.
  pub(crate) fn watch_input_arrivals(&self) -> watch::Receiver<()> {
    self.arrivals.0.subscribe()
  }
  pub(crate) fn first_deferred_input(&self) -> Result<Option<EntryId>, SessionError> {
    self.read(|tx| first_deferred(tx.store, tx.record))
  }
  pub(crate) fn claim_deferred_input(&mut self, entry: Option<EntryId>) {
    self.deferred_input = entry;
  }
  /// Only input permitted for this run wakes it at a turn or standby boundary.
  pub(crate) fn has_queued_input(&self) -> Result<bool, SessionError> {
    let claimed = self.deferred_input;
    self.read(move |tx| tx.has_permitted_input(claimed))
  }
  /// A receipt for steering resumes only while its exact entry is still pending.
  pub(crate) fn has_scheduled_input(&self, entry: Option<EntryId>) -> Result<bool, SessionError> {
    self.read(move |tx| match entry {
      None => tx.has_permitted_input(None),
      Some(entry) => Ok(tx.pending_ids()?.contains(&entry) && tx.load_entry(entry)?.can_steer()),
    })
  }
  /// Provider validation sees the input the current run could consume, not deferred entries.
  pub(crate) fn pending_input_messages(&self) -> Result<Vec<Message>, SessionError> {
    let claimed = self.deferred_input;
    self.read(move |tx| {
      let mut messages = Vec::new();
      for id in tx.pending_ids()? {
        let entry = tx.load_entry(id)?;
        if entry.permitted(claimed) {
          messages.push(entry.message.clone());
        }
      }
      Ok(messages)
    })
  }
  /// Notice durable queued input at a stable boundary. Already-running phases are unchanged.
  pub fn collect_inputs(&mut self) -> Result<(), SessionError> {
    if !matches!(self.record.state, SessionState::Idle) || !self.has_queued_input()? {
      return Ok(());
    }
    let claimed = self.deferred_input;
    self.update(move |transaction| {
      if transaction.has_permitted_input(claimed)? {
        transaction.transition_to(SessionState::Ready { completed_turns: 0, needs_model: true })?;
      }
      Ok(())
    })
  }
}
impl SessionTransaction<'_, '_> {
  pub(in crate::session) fn remember_instruction_update(&mut self, message: &Message) {
    if let Message::System { metadata, .. } = message
      && let (Some(source), Some(text)) = (
        metadata["next_generation_instruction"]["source"].as_str(),
        metadata["next_generation_instruction"]["text"].as_str(),
      )
    {
      self.record.next_generation_instructions.insert(source.into(), text.into());
    }
  }
  pub(super) fn pending_ids(&mut self) -> Result<Vec<EntryId>, SessionError> {
    Ok(
      self
        .store
        .read_from::<EntryId>(&self.record.queue, self.record.queue_head)?
        .into_iter()
        .map(|id| *id)
        .collect(),
    )
  }
  pub(super) fn has_permitted_input(
    &mut self,
    claimed: Option<EntryId>,
  ) -> Result<bool, SessionError> {
    let mut at = self.record.queue_head;
    loop {
      let page = self.store.read_page::<EntryId>(&self.record.queue, at, 64)?;
      for id in page.items {
        if self.load_entry(*id)?.permitted(claimed) {
          return Ok(true);
        }
      }
      match page.next {
        Some(next) => at = next,
        None => return Ok(false),
      }
    }
  }
  /// Put the eligible entries in the consumed prefix, keeping deferred positions in order.
  /// The real consumption range, generation references and history commit in one transaction.
  pub(super) fn consume_inputs(&mut self, claimed: Option<EntryId>) -> Result<bool, SessionError> {
    let queue = self.record.queue.clone();
    let queue_start = self.record.queue_head;
    let original = self.pending_ids()?;
    let mut eligible = Vec::new();
    let mut deferred = Vec::new();
    for id in original.iter().copied() {
      let entry = self.load_entry(id)?;
      if entry.permitted(claimed) {
        eligible.push(entry);
      } else {
        deferred.push(id);
      }
    }
    if eligible.is_empty() {
      return Ok(false);
    }
    for (offset, (id, previous)) in
      eligible.iter().map(|entry| entry.id).chain(deferred).zip(original).enumerate()
    {
      if id != previous {
        self.store.set_item(&queue, queue_start + offset as u64, &id)?;
      }
    }
    let generation = self.load_generation(self.record.active)?;
    let queue_end = queue_start + eligible.len() as u64;
    for entry in eligible {
      self.remember_instruction_update(&entry.message);
      self.store.append_item(&generation.entries, &entry.id)?;
      self.record_history(Fact::Message(&entry), self.record.active_model_call)?;
    }
    self.record.queue_head = queue_end;
    self.record_event(SessionEvent::InputsConsumed { queue_start, queue_end })?;
    Ok(true)
  }
}

/// Serialize publication with mutations, so a late returning older transaction cannot overwrite
/// a newer count. Readers only access the atomic value and never wait for a database operation.
pub(super) struct QueueSize {
  pub mutation: Mutex<()>,
  pub total: AtomicU64,
}
impl QueueSize {
  pub fn new(total: u64) -> Self {
    Self { mutation: Mutex::new(()), total: AtomicU64::new(total) }
  }
  pub fn publish(&self, total: u64) {
    self.total.store(total, Ordering::Release);
  }
}

impl<R: std::ops::Deref<Target = SessionRecord>> SessionTransaction<'_, '_, R> {
  pub(in crate::session) fn append_input(
    &mut self,
    message: Message,
    mode: InputMode,
  ) -> Result<EntryId, SessionError> {
    let entry = self.store_input_entry(message, mode)?;
    self.store.append_item(&self.record.queue, &entry)?;
    self.record_event(SessionEvent::MessageQueued { entry })?;
    Ok(entry)
  }
}

fn first_deferred(
  store: &mut Transaction<'_>,
  record: &SessionRecord,
) -> Result<Option<EntryId>, SessionError> {
  let mut at = record.queue_head;
  loop {
    let page = store.read_page::<EntryId>(&record.queue, at, 64)?;
    for id in page.items {
      if !super::persistence::load_entry(store, &record.entries, *id)?.can_steer() {
        return Ok(Some(*id));
      }
    }
    match page.next {
      Some(next) => at = next,
      None => return Ok(None),
    }
  }
}

impl Entry {
  fn permitted(&self, claimed: Option<EntryId>) -> bool {
    self.can_steer() || claimed == Some(self.id)
  }
  pub(super) fn can_steer(&self) -> bool {
    self.input_mode.unwrap_or_default().is_steer()
  }
}
