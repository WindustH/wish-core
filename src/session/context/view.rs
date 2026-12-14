//! Owned, immutable capture; slicing and concatenation copy ranges, not message bodies.
//! No database lock, transaction or session borrow survives the capture.
use super::{EntryRequest, GenerationId, validate_tool_pairs};
use crate::{
  protocol::{Message, Request, error::Error, model_use::context::replay_boundaries},
  session::{
    EntryId, EntryOrigin, Session, SessionError, SessionSender, SessionState, TokenEstimator,
    persistence::{SessionRecord, SessionTransaction},
    queue::QueueSize,
  },
  storage::{ListId, StorageError},
  utils::time::Timestamp,
};
use std::{
  ops::Range,
  sync::{Arc, Weak},
};

/// Which changes between snapshot and publication can be accepted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CommitMode {
  Exact,
  /// Preserve the complete suffix appended since capture, never unconsumed queue entries.
  AppendOnly,
}

/// A capture belongs to one open session incarnation, not just its reusable string ID.
/// The trusted request-only instruction is outside the numbered entries.
#[derive(Clone)]
pub struct ContextSnapshot(Arc<Capture>);
struct Capture {
  owner: Weak<QueueSize>,
  generation: GenerationId,
  list: ListId,
  settings: Vec<u8>,
  projection: EntryRequest,
  fixed: usize,
  writable: bool,
  source_len: u64,
}

fn settings(record: &SessionRecord) -> Result<Vec<u8>, SessionError> {
  serde_json::to_vec(&(
    &record.config,
    &record.custom_instructions,
    &record.next_generation_tools,
    &record.next_generation_instructions,
    record.last_run,
  ))
  .map_err(|e| StorageError::from(e).into())
}

impl SessionTransaction<'_, '_> {
  fn capture(&mut self, owner: Weak<QueueSize>) -> Result<ContextSnapshot, SessionError> {
    let (active, mut projection) = self.build_active_context()?;
    if matches!(self.record.state, SessionState::ExecutingTools { .. }) {
      // A call and every result in the batch form one replay unit. Never expose a half turn.
      while matches!(
        projection.messages.last(),
        Some(Message::Assistant { .. } | Message::Reasoning { .. } | Message::ToolUse { .. })
      ) {
        projection.messages.pop();
        projection.entries.pop();
      }
    }
    let source_len = projection.entries.len() as u64;
    self.project(owner, active, projection, source_len, self.record.state.is_stable())
  }
  fn project(
    &self,
    owner: Weak<QueueSize>,
    active: super::Generation,
    projection: EntryRequest,
    source_len: u64,
    writable: bool,
  ) -> Result<ContextSnapshot, SessionError> {
    validate_tool_pairs(projection.messages.iter())?;
    let fixed = projection.messages.iter().take_while(|m| m.is_fixed_instruction()).count();
    Ok(ContextSnapshot(Arc::new(Capture {
      owner,
      generation: active.id,
      list: active.entries,
      settings: settings(self.record)?,
      projection,
      fixed,
      writable,
      source_len,
    })))
  }
}

impl SessionSender {
  /// Capture even during a model or tool call. Such a partial-boundary view is read-only.
  pub fn snapshot(&self) -> Result<ContextSnapshot, SessionError> {
    let owner = Arc::downgrade(&self.queue_size);
    let key = self.key.clone();
    self.storage.rehearse(move |store| {
      let mut record = (*store.load_object::<SessionRecord>(&key)?).clone();
      SessionTransaction { record: &mut record, store, key: &key, recorded_at: Timestamp::now() }
        .capture(owner)
    })
  }
}
impl Session {
  pub fn snapshot(&self) -> Result<ContextSnapshot, SessionError> {
    let owner = Arc::downgrade(&self.queue_size);
    self.read(move |tx| tx.capture(owner))
  }

  /// Project an ordered selection from active and standby entries for probing. It is not a
  /// capture of the original active list and cannot be passed to `commit_context`.
  pub fn project(&self, entries: Vec<EntryId>) -> Result<ContextSnapshot, SessionError> {
    let owner = Arc::downgrade(&self.queue_size);
    self.read(move |tx| {
      let active = tx.load_generation(tx.record.active)?;
      let standby = tx.load_generation(tx.record.standby)?;
      let source = tx.store.read_from::<EntryId>(&active.entries, 0)?;
      let source_len = source.len() as u64;
      let allowed: std::collections::HashSet<_> = source
        .into_iter()
        .chain(tx.store.read_from::<EntryId>(&standby.entries, 0)?)
        .map(|id| *id)
        .collect();
      if let Some(&id) = entries.iter().find(|id| !allowed.contains(id)) {
        return Err(SessionError::InvalidEntry(id));
      }
      let projection = tx.build_entry_context(entries)?;
      tx.project(owner, active, projection, source_len, false)
    })
  }
  /// Atomically publish a candidate based on this owner. An obsolete candidate is never
  /// rebased across a generation switch, settings edit or change to the original prefix.
  /// Model-specific validation and any network reads belong before this transaction.
  pub fn commit_context(
    &mut self,
    context: Context,
    mode: CommitMode,
  ) -> Result<GenerationId, SessionError> {
    self.require_stable()?;
    let base = &context.snapshot.0;
    if !base.writable || !base.owner.ptr_eq(&Arc::downgrade(&self.queue_size)) {
      return Err(SessionError::StaleGeneration);
    }
    context.validate()?;
    context.preserve_fixed()?;
    if base.fixed > 0
      && !matches!(context.parts.first(), Some(Piece::Stored(range)) if range.start == 0 && range.end >= base.fixed)
    {
      return Err(SessionError::InvalidEntry(base.projection.entries[0]));
    }
    self.update_with_durability(true, move |tx| tx.commit_view(context, mode))
  }
}
impl SessionTransaction<'_, '_> {
  fn commit_view(
    &mut self,
    context: Context,
    mode: CommitMode,
  ) -> Result<GenerationId, SessionError> {
    let base = &context.snapshot.0;
    let active = self.load_generation(self.record.active)?;
    if active.id != base.generation
      || active.entries != base.list
      || settings(self.record)? != base.settings
    {
      return Err(SessionError::StaleGeneration);
    }
    let current = self.store.read_from::<EntryId>(&active.entries, 0)?;
    let len = base.projection.entries.len();
    if current.len() < len
      || (mode == CommitMode::Exact && current.len() != len)
      || current[..len].iter().map(|id| **id).ne(base.projection.entries.iter().copied())
    {
      return Err(SessionError::StaleGeneration);
    }
    // Managed instruction changes are installed by switch_active. Do not silently include
    // a replacement requested after this candidate was validated.
    for id in self.pending_ids()? {
      let entry = self.load_entry(id)?;
      if matches!(&entry.message, Message::System { metadata, .. } if metadata.get("next_generation_instruction").is_some())
      {
        return Err(SessionError::StaleGeneration);
      }
    }
    // Take only entry IDs before prepare replaces the standby list. Never carry work
    // across a new replay unit formed by a splice (e.g. an inserted assistant note).
    let retained = if context.retain_standby && current.len() == len {
      let cuts = context.replay_boundaries().map_err(|_| SessionError::UnpairedTools)?;
      let prefix = match context.parts.first() {
        Some(Piece::Stored(range)) if range.start == 0 => range.end,
        _ => 0,
      };
      self.standby_prefix(&active, base.projection.entries.as_slice(), prefix, &cuts)?
    } else {
      None
    };
    let mut entries = Vec::with_capacity(context.len + current.len() - len);
    for part in context.parts {
      match part {
        Piece::Stored(range) => entries.extend_from_slice(&base.projection.entries[range]),
        Piece::Inline(message) => {
          entries.push(self.store_entry(Arc::unwrap_or_clone(message), EntryOrigin::Context)?)
        }
      }
    }
    entries.extend(current[len..].iter().map(|id| **id));
    self.prepare_generation(entries)?;
    // With no intervening transaction, prepare already validated precisely this list (including
    // any append-only suffix). No second SQLite pass over the message bodies is necessary.
    self.promote_standby()?;
    if let Some((ids, end)) = retained {
      // Promotion can install deferred instructions, changing even an untouched prefix.
      let next = self.load_generation(self.record.active)?;
      let installed = self.store.read_page::<EntryId>(&next.entries, 0, end)?;
      if next.compaction_cursor == active.compaction_cursor
        && installed.items.iter().map(|id| **id).eq(base.projection.entries[..end].iter().copied())
      {
        self.append_standby(&ids, ids.len() as u64, Some((next.id, end as u64)))?;
        return Ok(next.id);
      }
    }
    self.append_standby(&[], 0, None)?;
    Ok(self.record.active)
  }
}
impl ContextSnapshot {
  pub fn projection(&self) -> &EntryRequest {
    &self.0.projection
  }
  pub(super) fn check_owner(&self, session: &Session) -> Result<(), SessionError> {
    let base = &self.0;
    if !base.owner.ptr_eq(&Arc::downgrade(&session.queue_size))
      || base.generation != session.record.active
      || settings(&session.record)? != base.settings
    {
      return Err(SessionError::StaleGeneration);
    }
    let list = base.list.clone();
    let source_len = base.source_len;
    session.read(move |tx| {
      let active = tx.load_generation(tx.record.active)?;
      if active.entries != list || tx.store.list_len::<EntryId>(&list)? != source_len {
        return Err(SessionError::StaleGeneration);
      }
      Ok(())
    })
  }
  pub(super) fn is_active_capture(&self) -> bool {
    self.0.writable
  }

  pub fn generation(&self) -> GenerationId {
    self.0.generation
  }
  pub fn entries(&self) -> &[EntryId] {
    &self.0.projection.entries
  }
  pub fn messages(&self) -> &[Message] {
    &self.0.projection.messages
  }
  pub fn fixed_prefix_len(&self) -> usize {
    self.0.fixed
  }
  pub fn context(&self) -> Context {
    self.slice(0..self.entries().len()).expect("whole range")
  }
  pub fn slice(&self, range: Range<usize>) -> Result<Context, SessionError> {
    let mut result =
      Context { snapshot: self.clone(), parts: Vec::new(), len: 0, retain_standby: false };
    result.extend(range)?;
    Ok(result)
  }
  /// Materialize the unmodified snapshot, moving rather than copying on the single-owner path.
  pub fn into_request(self) -> Request {
    match Arc::try_unwrap(self.0) {
      Ok(capture) => capture.projection.into_request(),
      Err(shared) => Self(shared).context().request(),
    }
  }
}

#[derive(Clone)]
enum Piece {
  Stored(Range<usize>),
  Inline(Arc<Message>),
}
/// A flat sequence of ranges over one snapshot and optional new messages. No chains of views.
#[derive(Clone)]
pub struct Context {
  snapshot: ContextSnapshot,
  parts: Vec<Piece>,
  len: usize,
  retain_standby: bool,
}
impl Context {
  /// On publication, keep completed standby summaries covering an unchanged,
  /// replayable source prefix. Does not summarize, charge or change the view itself.
  pub fn retain_standby_prefix(&mut self) {
    self.retain_standby = true;
  }
  pub fn len(&self) -> usize {
    self.len
  }
  pub fn is_empty(&self) -> bool {
    self.len == 0
  }
  /// All ranges are coordinates in the original snapshot, not in the mutable candidate.
  pub fn extend(&mut self, range: Range<usize>) -> Result<&mut Self, SessionError> {
    if range.start > range.end || range.end > self.snapshot.entries().len() {
      return Err(StorageError::InvalidRange.into());
    }
    if !range.is_empty() {
      self.len = self.len.checked_add(range.len()).ok_or(StorageError::InvalidRange)?;
      if let Some(Piece::Stored(last)) = self.parts.last_mut()
        && last.end == range.start
      {
        last.end = range.end;
      } else {
        self.parts.push(Piece::Stored(range));
      }
    }
    Ok(self)
  }
  pub fn push(&mut self, message: Message) -> &mut Self {
    self.parts.push(Piece::Inline(Arc::new(message)));
    self.len += 1;
    self
  }
  pub fn messages(&self) -> impl Iterator<Item = &Message> {
    self.parts.iter().flat_map(|part| match part {
      Piece::Stored(range) => self.snapshot.messages()[range.clone()].iter(),
      Piece::Inline(message) => std::slice::from_ref(message.as_ref()).iter(),
    })
  }
  pub fn replay_boundaries(&self) -> Result<Vec<usize>, Error> {
    replay_boundaries(self.messages())
  }
  /// Verify both the assembled tool protocol and where each stored span cuts its source.
  /// Use `ModelCaller::validate_request` separately for provider-specific rendering.
  pub fn validate(&self) -> Result<(), SessionError> {
    validate_tool_pairs(self.messages())?;
    let boundaries =
      replay_boundaries(self.snapshot.messages()).map_err(|_| SessionError::UnpairedTools)?;
    for piece in &self.parts {
      if let Piece::Stored(range) = piece {
        for at in [range.start, range.end] {
          if boundaries.binary_search(&at).is_err() {
            return Err(SessionError::InvalidEntry(self.snapshot.entries()[at]));
          }
        }
      }
    }
    Ok(())
  }
  fn preserve_fixed(&self) -> Result<(), SessionError> {
    let mut expected = self
      .snapshot
      .messages()
      .iter()
      .enumerate()
      .filter(|(_, m)| m.is_fixed_instruction())
      .map(|(i, _)| i);
    for part in &self.parts {
      if let Piece::Stored(range) = part {
        for i in range.clone().filter(|&i| self.snapshot.messages()[i].is_fixed_instruction()) {
          if expected.next() != Some(i) {
            return Err(SessionError::InvalidEntry(self.snapshot.entries()[i]));
          }
        }
      }
    }
    if let Some(i) = expected.next() {
      return Err(SessionError::InvalidEntry(self.snapshot.entries()[i]));
    }
    Ok(())
  }
  pub(super) fn stored_candidate(
    self,
    session: &Session,
  ) -> Result<(GenerationId, Vec<EntryId>), SessionError> {
    self.snapshot.check_owner(session)?;
    self.validate()?;
    let mut entries = Vec::with_capacity(self.len);
    for part in self.parts {
      let Piece::Stored(range) = part else { return Err(SessionError::InvalidInput) };
      entries.extend_from_slice(&self.snapshot.entries()[range]);
    }
    Ok((self.snapshot.generation(), entries))
  }
  fn visible(&self) -> impl Iterator<Item = &Message> {
    self
      .snapshot
      .0
      .projection
      .instruction()
      .into_iter()
      .chain(self.messages().filter(|m| m.get_metadata()["event_retired"] != true))
  }
  pub fn estimate(&self, estimator: TokenEstimator) -> u64 {
    self
      .visible()
      .fold(estimator.estimate_request(&self.snapshot.0.projection.settings), |total, m| {
        total.saturating_add(estimator.estimate_message(m))
      })
  }
  /// Materialize for inference. This permits incomplete candidates for inspection; call
  /// `validate` before sending. Publication always validates independently.
  pub fn request(&self) -> Request {
    Request {
      conversation: self.visible().cloned().collect(),
      ..self.snapshot.0.projection.settings.clone()
    }
  }
}
