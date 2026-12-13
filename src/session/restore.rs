//! Validate archive rows at their native type owner. No application or runner is involved.
use super::{
  Entry, EntryId, EntryOrigin, Generation, GenerationStatus, HistoryItem, HistoryRecord,
  RunOutcome, Session, SessionError, SessionEvent, SessionState,
  history::{Fact, index::index_record},
  machine::ToolExecution,
  persistence::{SessionRecord, SessionTransaction},
  statistics::{ModelCallRecord, ModelCallStatus},
};
use crate::{
  protocol::{ContentBlock, Message},
  storage::{ListId, Storage, StorageError, StoredValue, Transaction, archive::ArchiveRows},
  utils::time::Timestamp,
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RestoreSession {
  pub queued: u64,
  pub unfinished: bool,
  pub required_blobs: BTreeSet<String>,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct RestoreOwner(String);
impl StoredValue for RestoreOwner {
  const KIND: &'static str = "wish_core::session::restore::Owner";
}
fn invalid() -> SessionError {
  StorageError::Corrupt("invalid session archive records".into()).into()
}
fn decode<T: StoredValue>(bytes: &[u8]) -> Result<T, SessionError> {
  Ok(serde_json::from_slice(bytes).map_err(StorageError::from)?)
}
fn state_batch(state: &SessionState) -> Option<&ListId> {
  match state {
    SessionState::ExecutingTools { batch, .. } => Some(batch),
    SessionState::Compacting { resume } => state_batch(resume),
    _ => None,
  }
}
fn owned_list(name: &str, key: &str, max: u64) -> bool {
  name
    .strip_prefix(key)
    .and_then(|part| part.strip_prefix("/lists/"))
    .is_some_and(|part| part.parse::<u64>().is_ok_and(|id| id < max && id.to_string() == part))
}
impl Session {
  pub fn restore_collision(storage: &Storage, id: &str) -> Result<bool, StorageError> {
    let key = Self::build_key(id);
    if let Err(error) = storage.claim_owner(&key) {
      return match error {
        StorageError::AlreadyOpen(_) => Ok(true),
        other => Err(other),
      };
    }
    storage.rehearse(move |tx| tx.archive_namespace_exists(&key))
  }
  pub fn discard_restore(
    storage: &Storage,
    ids: Vec<String>,
    op: String,
  ) -> Result<(), StorageError> {
    storage.transaction(move |tx| {
      for id in ids {
        let key = Self::build_key(&id);
        match tx.load_object::<RestoreOwner>(&format!("{key}/restore-owner")) {
          Ok(owner) if owner.0 == op => tx.delete_namespace(&key)?,
          Ok(_) | Err(StorageError::NotFound(_)) => (),
          Err(error) => return Err(error),
        }
      }
      Ok(())
    })
  }
  pub fn restore_rows(
    storage: &Storage,
    sources: Vec<(String, ArchiveRows)>,
    op: Option<String>,
  ) -> Result<BTreeMap<String, RestoreSession>, SessionError> {
    // Hold namespace ownership across the import. SQL also checks every object/list/key, even
    // orphan data without a header. The ownership markers commit with the rows they identify.
    let _owners = sources
      .iter()
      .map(|(id, _)| storage.claim_owner(&Self::build_key(id)))
      .collect::<Result<Vec<_>, _>>()?;
    storage.transaction(move |store| {
      let mut result = BTreeMap::new();
      for (id, mut rows) in sources {
        let key = Self::build_key(&id);
        let record = validate_rows(&key, &mut rows)?;
        store.insert_archive_rows(&key, rows)?;
        let summary = settle(store, &key, record)?;
        if let Some(op) = &op {
          store.create_object(&format!("{key}/restore-owner"), &RestoreOwner(op.clone()))?;
        }
        result.insert(id, summary);
      }
      Ok(result)
    })
  }
}

fn validate_rows(key: &str, rows: &mut ArchiveRows) -> Result<SessionRecord, SessionError> {
  let mut names: BTreeSet<_> = rows.objects.iter().map(|(name, _, _)| name.clone()).collect();
  if names.len() != rows.objects.len() {
    return Err(invalid());
  }
  let mut header = None;
  let mut objects = Vec::with_capacity(rows.objects.len());
  for (mut name, kind, value) in std::mem::take(&mut rows.objects) {
    if name == key && kind == SessionRecord::KIND {
      header = Some(decode::<SessionRecord>(&value)?);
    } else if let Some(suffix) = name.strip_prefix(key) {
      if suffix == "/restore-owner" && kind == RestoreOwner::KIND {
        decode::<RestoreOwner>(&value)?;
        continue; // Never import provenance from a previous restore.
      }
      let receipt = suffix.strip_prefix("/input-receipts/");
      let known = receipt.is_some_and(canonical_uuid)
        || suffix.strip_prefix("/restored-input-receipts/").is_some_and(|part| {
          part.split_once('/').map_or_else(
            || canonical_uuid(part),
            |(id, serial)| {
              canonical_uuid(id)
                && serial.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == serial)
            },
          )
        });
      if kind != super::queue::InputReceipt::KIND || !known {
        return Err(invalid());
      }
      decode::<super::queue::InputReceipt>(&value)?;
      if let Some(id) = receipt {
        // Keep all earlier incarnations and never import a binding to the live key namespace.
        let base = format!("{key}/restored-input-receipts/{id}");
        name = base.clone();
        let mut ordinal = 0u64;
        while !names.insert(name.clone()) {
          ordinal += 1;
          name = format!("{base}/{ordinal}");
        }
      }
    } else {
      return Err(invalid());
    }
    objects.push((name, kind, value));
  }
  rows.objects = objects;
  let record = header.ok_or_else(invalid)?;
  if matches!(&record.custom_instructions, Some(super::CustomInstructions::Text(text))
    if text.len() > super::MAX_CUSTOM_INSTRUCTIONS)
  {
    return Err(invalid());
  }
  record.config.validate()?;
  let fixed = [
    (&record.entries, "entries", Entry::KIND),
    (&record.events, "events", SessionEvent::KIND),
    (&record.history, "history", HistoryRecord::KIND),
    (&record.generations, "generations", Generation::KIND),
    (&record.queue, "queue", EntryId::KIND),
    (&record.model_calls, "model_calls", ModelCallRecord::KIND),
  ];
  for (list, suffix, kind) in fixed {
    if list.0 != format!("{key}/{suffix}") || rows.lists.get(&list.0).is_none_or(|l| l.kind != kind)
    {
      return Err(invalid());
    }
  }
  if record.queue_head > rows.lists[&record.queue.0].length || record.active == record.standby {
    return Err(invalid());
  }
  if let Some(run) = record.last_run {
    let history = &rows.lists[&record.history.0];
    let index = usize::try_from(run.sequence).map_err(|_| invalid())?;
    let bytes = history.items.get(index).ok_or_else(invalid)?;
    // Pruning may release the history and its event but must not remove last_run from the header.
    if !bytes.is_empty() {
      let HistoryItem::Event(event) = decode::<HistoryRecord>(bytes)?.item else {
        return Err(invalid());
      };
      let index = usize::try_from(event.0).map_err(|_| invalid())?;
      let bytes = rows.lists[&record.events.0].items.get(index).ok_or_else(invalid)?;
      if !matches!(decode::<SessionEvent>(bytes)?, SessionEvent::ChatRunSettled { outcome } if outcome == run.outcome)
      {
        return Err(invalid());
      }
    }
  }
  let mut found_batch = false;
  for (name, list) in &rows.lists {
    let fixed = [
      &record.entries,
      &record.events,
      &record.history,
      &record.generations,
      &record.queue,
      &record.model_calls,
    ];
    if !fixed.iter().any(|id| &id.0 == name) && !owned_list(name, key, record.next_list_id) {
      return Err(invalid());
    }
    if list.kind == ToolExecution::KIND {
      if state_batch(&record.state).is_none_or(|batch| &batch.0 != name) || list.length == 0 {
        return Err(invalid());
      }
      found_batch = true;
    }
    if list.length != list.items.len() as u64 {
      return Err(invalid());
    }
    for (position, bytes) in list.items.iter().enumerate() {
      if bytes.is_empty() {
        if matches!(list.kind.as_str(), k if [Entry::KIND,SessionEvent::KIND,HistoryRecord::KIND].contains(&k))
        {
          continue;
        }
        return Err(invalid());
      }
      match list.kind.as_str() {
        Entry::KIND if name == &record.entries.0 => {
          let entry = decode::<Entry>(bytes)?;
          if entry.id.0 != position
            || (entry.input_mode.is_some()
              && (entry.origin != EntryOrigin::Input
                || !matches!(entry.message, Message::User { .. })))
          {
            return Err(invalid());
          }
        }
        SessionEvent::KIND if name == &record.events.0 => {
          decode::<SessionEvent>(bytes)?;
        }
        HistoryRecord::KIND if name == &record.history.0 => {
          if decode::<HistoryRecord>(bytes)?.sequence != position as u64 {
            return Err(invalid());
          }
        }
        Generation::KIND if name == &record.generations.0 => {
          if decode::<Generation>(bytes)?.id.0 != position {
            return Err(invalid());
          }
        }
        ModelCallRecord::KIND if name == &record.model_calls.0 => {
          decode::<ModelCallRecord>(bytes)?;
        }
        EntryId::KIND => {
          decode::<EntryId>(bytes)?;
        }
        ToolExecution::KIND => {
          decode::<ToolExecution>(bytes)?;
        }
        _ => return Err(invalid()),
      }
    }
  }
  if found_batch != state_batch(&record.state).is_some() {
    return Err(invalid());
  }
  Ok(record)
}
fn canonical_uuid(value: &str) -> bool {
  uuid::Uuid::parse_str(value).is_ok_and(|id| id.to_string() == value)
}
fn images(message: &Message, required: &mut BTreeSet<String>) -> Result<(), SessionError> {
  let content = match message {
    Message::User { content, .. }
    | Message::Assistant { content, .. }
    | Message::System { content, .. }
    | Message::Developer { content, .. } => content,
    _ => return Ok(()),
  };
  for part in content {
    if let ContentBlock::ImageRef { blob_id, .. } | ContentBlock::MediaRef { blob_id, .. } = part {
      if !crate::storage::blobs::is_blob_id(blob_id) {
        return Err(invalid());
      }
      required.insert(blob_id.clone());
    }
  }
  Ok(())
}
fn settle(
  store: &mut Transaction<'_>,
  key: &str,
  mut record: SessionRecord,
) -> Result<RestoreSession, SessionError> {
  let mut tx =
    SessionTransaction { record: &mut record, store, key, recorded_at: Timestamp::now() };
  let mut result =
    RestoreSession { queued: 0, unfinished: false, required_blobs: Default::default() };
  let active = tx.load_generation(tx.record.active)?;
  let standby = tx.load_generation(tx.record.standby)?;
  if active.status != GenerationStatus::Active || standby.status != GenerationStatus::Standby {
    return Err(invalid());
  }
  let mut runnable_entries = BTreeSet::new();
  for generation in tx.store.read_from::<Generation>(&tx.record.generations, 0)? {
    generation.config.validate()?;
    let size = tx.store.list_len::<EntryId>(&generation.entries)?;
    if !owned_list(&generation.entries.0, key, tx.record.next_list_id)
      || generation.compaction_cursor > size
      || ((generation.id == active.id) != (generation.status == GenerationStatus::Active))
      || ((generation.id == standby.id) != (generation.status == GenerationStatus::Standby))
      || generation.source.is_some_and(|(id, _)| id == generation.id)
    {
      return Err(invalid());
    }
    if let Some((id, end)) = generation.source {
      let source = tx.load_generation(id)?;
      if end > tx.store.list_len::<EntryId>(&source.entries)? {
        return Err(invalid());
      }
    }
    if generation.status != GenerationStatus::Sealed {
      for id in tx.store.read_from::<EntryId>(&generation.entries, 0)? {
        runnable_entries.insert(id.0);
        let entry = tx.load_entry(*id)?;
        images(&entry.message, &mut result.required_blobs)?;
      }
    }
  }
  if let SessionState::Suspended { outcome } = tx.record.state
    && !matches!(tx.load_event(outcome)?.as_ref(), SessionEvent::Finished(_))
  {
    return Err(invalid());
  }
  if let Some(id) = tx.record.active_model_call
    && tx.store.get_item::<ModelCallRecord>(&tx.record.model_calls, id.0)?.is_none()
  {
    return Err(invalid());
  }
  let history = tx.record.history.clone();
  let entries = tx.record.entries.clone();
  let events = tx.record.events.clone();
  let generations = tx.record.generations.clone();
  let model_calls = tx.record.model_calls.clone();
  tx.store.for_each_item::<HistoryRecord, SessionError>(&history, 0, |store, record| {
    if store.get_item::<Generation>(&generations, record.generation.0 as u64)?.is_none()
      || record.model_call_id.is_some_and(|id| {
        store.get_item::<ModelCallRecord>(&model_calls, id.0).ok().flatten().is_none()
      })
    {
      return Err(invalid());
    }
    match record.item {
      HistoryItem::Message(id) => {
        let entry = super::persistence::load_entry(store, &entries, id)?;
        index_record(store, &history, record, Fact::Message(&entry))?;
      }
      HistoryItem::Event(id) => {
        let event = super::persistence::load_event(store, &events, id)?;
        index_record(store, &history, record, Fact::Event(id, &event))?;
      }
    }
    Ok(())
  })?;
  let queue = tx.record.queue.clone();
  let end = tx.store.list_len::<EntryId>(&queue)?;
  let pending = tx.store.read_from::<EntryId>(&queue, tx.record.queue_head)?;
  for id in pending {
    let entry = tx.load_entry(*id)?;
    if runnable_entries.contains(&id.0)
      || entry.origin != EntryOrigin::Input
      || !super::context::is_input(&entry.message)
    {
      return Err(invalid());
    }
    images(&entry.message, &mut result.required_blobs)?;
    // Explicit history record only: do not add it to active context or emit InputsConsumed.
    tx.record_history(Fact::Message(&entry), None)?;
    tx.record_event(SessionEvent::Application(
      json!({"type":"archive_pending_input_inactive","entry":id.as_ref()}),
    ))?;
    result.queued += 1;
  }
  tx.record.queue_head = end;
  tx.record.next_generation_instructions.clear();
  tx.record.next_generation_tools = None;
  let mut tools = BTreeMap::new();
  let mut shells = BTreeSet::new();
  tx.store.for_each_item::<SessionEvent, SessionError>(&events, 0, |_, event| {
    if let SessionEvent::Application(value) = event.as_ref()
      && let Some(id) = value["id"].as_str()
    {
      match value["type"].as_str() {
        Some("background_execution_started") => {
          shells.insert(id.to_owned());
        }
        Some("background_execution_finished") => {
          shells.remove(id);
        }
        Some("background_tool_started") => {
          let call: super::ToolCall =
            serde_json::from_value(value["call"].clone()).map_err(StorageError::from)?;
          tools.insert(id.to_owned(), call);
        }
        Some("background_tool_finished") => {
          tools.remove(id);
        }
        _ => (),
      }
    }
    Ok(())
  })?;
  result.unfinished =
    !matches!(tx.record.state, SessionState::Idle | SessionState::Suspended { .. })
      || !tools.is_empty()
      || !shells.is_empty();
  // Reuse engine interruption semantics (including started-but-unknown tool outcomes).
  tx.settle_interrupted()?;
  if matches!(tx.record.state, SessionState::Ready { .. }) || tx.record.active_model_call.is_some()
  {
    tx.finish_run(RunOutcome::Interrupted)?;
    result.unfinished = true;
  }
  // Independently running summaries may have left a call that is not the active conversation.
  let calls = tx.store.read_from::<ModelCallRecord>(&model_calls, 0)?;
  for call in calls {
    if call.status == ModelCallStatus::Running {
      let mut call = (*call).clone();
      call.abandon(ModelCallStatus::Interrupted, tx.recorded_at);
      tx.store.set_item(&model_calls, call.id.0, &call)?;
      result.unfinished = true;
    }
  }
  for id in shells {
    tx.record_event(SessionEvent::Application(json!({"type":"background_execution_finished","id":id,"result":{"process":{"status":"unknown"}},"archive_inactive":true})))?;
  }
  for (id, call) in tools {
    tx.record_event(SessionEvent::Application(json!({"type":"background_tool_finished","id":id,"call":call,"result":{"status":"unknown"},"archive_inactive":true})))?;
  }
  for generation in [tx.load_generation(tx.record.active)?, tx.load_generation(tx.record.standby)?]
  {
    let messages = tx
      .store
      .read_from::<EntryId>(&generation.entries, 0)?
      .into_iter()
      .map(|id| tx.load_entry(*id))
      .collect::<Result<Vec<_>, _>>()?;
    super::context::validate_tool_pairs(messages.iter().map(|entry| &entry.message))?;
    for entry in messages {
      images(&entry.message, &mut result.required_blobs)?;
    }
  }
  // Only live owners use the local descriptor commit fence. Restore uses its separately
  // validated, scrubbed descriptor and never replays selection from this live overlay.
  tx.record.settings_commit = None;
  safe_context(&mut tx)?;
  tx.store.save_object(key, &*tx.record)?;
  Ok(result)
}

pub(super) const RESTORED_ENVIRONMENT_NOTICE: &str = "This session was restored. Its historical shell, working directory and external links were not reactivated. Use only explicitly configured current resources.";

fn safe_context(tx: &mut SessionTransaction<'_, '_>) -> Result<(), SessionError> {
  let active = tx.load_generation(tx.record.active)?;
  let mut standby = tx.load_generation(tx.record.standby)?;
  let context = tx.store.read_from::<EntryId>(&active.entries, 0)?;
  let list = tx.allocate_list::<EntryId>()?;
  let notice = tx.store_entry(
    Message::System {
      metadata: json!({"source":"wish_environment"}),
      content: vec![ContentBlock::Text { text: RESTORED_ENVIRONMENT_NOTICE.into() }],
    },
    EntryOrigin::Context,
  )?;
  let mut ids = vec![notice];
  let mut cursor = u64::from(active.compaction_cursor > 0);
  for (index, id) in context.into_iter().enumerate() {
    let entry = tx.load_entry(*id)?;
    if let Message::System { metadata, .. } = &entry.message
      && (metadata["source"] == "wish_environment"
        || metadata["next_generation_instruction"].is_object())
    {
      continue;
    }
    ids.push(*id);
    cursor += u64::from((index as u64) < active.compaction_cursor);
  }
  tx.store.append_items(&list, &ids)?;
  tx.record.config.tools.clear();
  tx.record.config.run.background_tools_on_input = false;
  let next = tx.append_generation(GenerationStatus::Active, list, cursor, None)?;
  tx.switch_active(next)?;
  standby.status = GenerationStatus::Sealed;
  tx.save_generation(&standby)?;
  tx.append_standby(&[], 0, None)?;
  Ok(())
}
