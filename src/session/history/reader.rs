//! History queries: filtered pages and reading records with what they record.
use super::{HistoryItem, HistoryRecord, query::*};
use crate::{
  session::{
    SessionError, SessionReader,
    persistence::{load_entry, load_event},
  },
  storage::{
    StorageError, Transaction,
    history_index::{IndexFilter, IndexHit, IndexPage, MetadataCondition},
  },
};
use std::sync::Arc;

pub struct CompactHistoryRow {
  pub sequence: u64,
  pub generation: u64,
  pub recorded_at: u64,
  pub kind: String,
  pub preview: String,
}

pub struct CompactHistoryPage {
  pub items: Vec<CompactHistoryRow>,
  pub next: Option<HistoryCursor>,
}

impl SessionReader {
  /// Resolve completed replies to inputs with a particular metadata path in one bounded
  /// snapshot. The caller chooses which model responses count, without reading unrelated turns.
  pub fn completed_replies(
    &self,
    metadata_path: String,
    cursor: Option<HistoryCursor>,
    limit: usize,
    accept: fn(&[crate::protocol::ContentBlock]) -> bool,
  ) -> Result<(Vec<CompletedReply>, Option<HistoryCursor>), SessionError> {
    validate_path(&metadata_path)?;
    validate_limit(limit)?;
    if cursor.as_ref().is_some_and(|cursor| cursor.order != HistoryOrder::NewestFirst) {
      return Err(SessionError::InvalidHistoryQuery("invalid reply query".into()));
    }
    let reader = self.clone();
    self.storage.transaction(move |tx| {
      let end = match &cursor {
        Some(cursor) => cursor.end_sequence,
        None => tx.list_len::<HistoryRecord>(&reader.history)?,
      };
      let hits = tx.reply_history_index(
        &reader.history, &metadata_path, end, cursor.map_or(end, |cursor| cursor.after_sequence), limit + 1,
      )?;
      let next = (hits.len() > limit).then(|| HistoryCursor {
        end_sequence: end, after_sequence: hits[limit - 1].input, order: HistoryOrder::NewestFirst,
      });
      let mut outcomes = std::collections::HashMap::new();
      let mut links = Vec::new();
      for hit in hits.into_iter().take(limit) {
        let (Some(finish), Some(reply)) = (hit.finish, hit.reply) else { continue };
        let complete = match outcomes.entry(finish) {
          std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
          std::collections::hash_map::Entry::Vacant(entry) => {
            let complete = if let Some(record) = tx.get_item::<HistoryRecord>(&reader.history, finish)? {
              matches!(reader.expand(tx, record)?.content, HistoryContent::Event(event)
                if matches!(&*event, crate::session::SessionEvent::Finished(crate::session::RunOutcome::Completed)))
            } else { false };
            *entry.insert(complete)
          }
        };
        if complete {
          let mut candidate = Some(reply);
          let mut visible_reply = None;
          while let Some(seq) = candidate {
            if reader.accepts_assistant(tx, seq, accept)? {
              visible_reply = Some(seq);
              break;
            }
            candidate = tx.previous_model_assistant(&reader.history, hit.input, seq)?;
          }
          if let Some(reply) = visible_reply {
            let metadata: serde_json::Value =
              serde_json::from_str(&hit.metadata).map_err(StorageError::from)?;
            links.push(CompletedReply { input: hit.input, reply, metadata });
          }
        }
      }
      Ok((links, next))
    })
  }
  pub fn query_history(
    &self,
    filter: HistoryFilter,
    page: HistoryPageRequest,
  ) -> Result<HistoryPage, SessionError> {
    validate_limit(page.limit)?;
    let filter = convert_filter(filter)?;
    if page.cursor.as_ref().is_some_and(|cursor| cursor.order != page.order) {
      return Err(SessionError::InvalidHistoryQuery("cursor order differs from page order".into()));
    }
    let reader = self.clone();
    self.storage.transaction(move |tx| {
      let end = match &page.cursor {
        Some(cursor) => cursor.end_sequence,
        None => tx.list_len::<HistoryRecord>(&reader.history)?,
      };
      let hits = tx.query_history_index(
        &reader.history,
        filter,
        IndexPage {
          end,
          after: page.cursor.map(|cursor| cursor.after_sequence),
          newest_first: page.order == HistoryOrder::NewestFirst,
          limit: page.limit + 1,
        },
      )?;
      let has_more = hits.len() > page.limit;
      let items = reader.load_matches(tx, hits.into_iter().take(page.limit))?;
      let next = if has_more {
        items.last().map(|item| HistoryCursor {
          end_sequence: end,
          after_sequence: item.record.sequence,
          order: page.order,
        })
      } else {
        None
      };
      Ok(HistoryPage { items, next, end_sequence: end })
    })
  }
  /// Current history length and ascending `ContextCompacted` sequence numbers in one snapshot.
  pub fn history_summary(&self) -> Result<(u64, Vec<u64>), SessionError> {
    let reader = self.clone();
    self.storage.transaction(move |tx| {
      let end = tx.list_len::<HistoryRecord>(&reader.history)?;
      let compactions = tx.event_sequences(&reader.history, "ContextCompacted")?;
      Ok((end, compactions))
    })
  }
  /// Compact indexed query with short single-line previews, without polluting the storage cache.
  /// `end` is the exclusive upper bound captured when resolving the anchor or cursor.
  /// When `page.cursor` is `None`, `start_after` optionally sets the initial sequence boundary
  /// (strictly `< start_after` for `NewestFirst`, strictly `> start_after` for `OldestFirst`).
  pub fn query_history_compact(
    &self,
    filter: HistoryFilter,
    page: HistoryPageRequest,
    end: u64,
    start_after: Option<u64>,
  ) -> Result<CompactHistoryPage, SessionError> {
    validate_limit(page.limit)?;
    let filter = convert_filter(filter)?;
    if page.cursor.as_ref().is_some_and(|cursor| cursor.order != page.order) {
      return Err(SessionError::InvalidHistoryQuery("cursor order differs from page order".into()));
    }
    let reader = self.clone();
    self.storage.transaction(move |tx| {
      let after = page.cursor.map(|cursor| cursor.after_sequence).or(start_after);
      let hits = tx.query_history_index(
        &reader.history,
        filter,
        IndexPage {
          end,
          after,
          newest_first: page.order == HistoryOrder::NewestFirst,
          limit: page.limit + 1,
        },
      )?;
      let has_more = hits.len() > page.limit;
      let mut items = Vec::with_capacity(hits.len().min(page.limit));
      for hit in hits.into_iter().take(page.limit) {
        let Some(record) = tx.get_item_uncached::<HistoryRecord>(&reader.history, hit.sequence)?
        else {
          continue;
        };
        let kind = hit.message_type.or(hit.event_type).unwrap_or_else(|| "record".into());
        let preview = record_preview(tx, &reader.entries, &reader.events, &record)?;
        items.push(CompactHistoryRow {
          sequence: record.sequence,
          generation: record.generation.0 as u64,
          recorded_at: record.recorded_at.0,
          kind,
          preview,
        });
      }
      let next = if has_more {
        items.last().map(|item| HistoryCursor {
          end_sequence: end,
          after_sequence: item.sequence,
          order: page.order,
        })
      } else {
        None
      };
      Ok(CompactHistoryPage { items, next })
    })
  }
  pub fn read_history_item(
    &self,
    sequence: u64,
  ) -> Result<Option<ExpandedHistoryRecord>, SessionError> {
    let reader = self.clone();
    self.storage.transaction(move |tx| {
      tx.get_item::<HistoryRecord>(&reader.history, sequence)?
        .map(|record| reader.expand(tx, record))
        .transpose()
    })
  }
  /// Expand timeline neighbors, not a protocol-ready replay fragment.
  pub fn read_history_around(
    &self,
    sequence: u64,
    before: usize,
    after: usize,
  ) -> Result<Vec<ExpandedHistoryRecord>, SessionError> {
    if before.checked_add(after).and_then(|count| count.checked_add(1)).is_none() {
      return Err(StorageError::InvalidRange.into());
    }
    validate_limit(before + after + 1)?;
    let reader = self.clone();
    self.storage.transaction(move |tx| {
      if sequence >= tx.list_len::<HistoryRecord>(&reader.history)? {
        return Ok(vec![]);
      }
      let start = sequence.saturating_sub(before as u64);
      // At most `before` records precede the sequence, so this cannot overflow.
      let count = (sequence - start) as usize + after + 1;
      let page = tx.read_page::<HistoryRecord>(&reader.history, start, count)?;
      let mut items = Vec::new();
      let mut bytes = 0usize;
      for record in page.items {
        let item = reader.expand(tx, record)?;
        bytes = bytes.saturating_add(
          serde_json::to_vec(&item)
            .map_err(|e| SessionError::InvalidHistoryQuery(e.to_string()))?
            .len(),
        );
        if bytes > 4 * 1024 * 1024 {
          return Err(SessionError::InvalidHistoryQuery(
            "history read exceeds 4 MiB; narrow before/after or read the resource file directly"
              .into(),
          ));
        }
        items.push(item);
      }
      Ok(items)
    })
  }
  fn accepts_assistant(
    &self,
    tx: &mut Transaction<'_>,
    sequence: u64,
    accept: fn(&[crate::protocol::ContentBlock]) -> bool,
  ) -> Result<bool, SessionError> {
    let Some(record) = tx.get_item::<HistoryRecord>(&self.history, sequence)? else {
      return Ok(false);
    };
    let HistoryItem::Message(entry_id) = record.item else { return Ok(false) };
    let entry = load_entry(tx, &self.entries, entry_id)?;
    Ok(matches!(&entry.message, crate::protocol::Message::Assistant{content,..} if accept(content)))
  }
  /// `record` with what it records.
  fn expand(
    &self,
    tx: &mut Transaction<'_>,
    record: Arc<HistoryRecord>,
  ) -> Result<ExpandedHistoryRecord, SessionError> {
    let content = match record.item {
      HistoryItem::Message(id) => HistoryContent::Message(load_entry(tx, &self.entries, id)?),
      HistoryItem::Event(id) => HistoryContent::Event(load_event(tx, &self.events, id)?),
    };
    Ok(ExpandedHistoryRecord { record, content })
  }
  fn load_matches(
    &self,
    tx: &mut Transaction<'_>,
    hits: impl Iterator<Item = IndexHit>,
  ) -> Result<Vec<HistoryMatch>, SessionError> {
    hits
      .map(|hit| {
        let record = tx
          .get_item::<HistoryRecord>(&self.history, hit.sequence)?
          .ok_or_else(|| StorageError::Corrupt("missing indexed history record".into()))?;
        Ok(HistoryMatch {
          record,
          event_type: hit.event_type,
          tool_name: hit.tool_name,
          message_type: hit
            .message_type
            .map(|name| serde_json::from_value(serde_json::Value::String(name)))
            .transpose()
            .map_err(StorageError::from)?,
        })
      })
      .collect()
  }
}
fn validate_limit(limit: usize) -> Result<(), SessionError> {
  if limit == 0 || limit > 1000 {
    return Err(SessionError::InvalidHistoryQuery(
      "history limit must be between 1 and 1000".into(),
    ));
  }
  Ok(())
}
const MAX_FILTER_CHOICES: usize = 128;
const MAX_METADATA_PREDICATES: usize = 16;
const MAX_NAME_BYTES: usize = 256;
const MAX_PATH_BYTES: usize = 512;
const MAX_VALUE_BYTES: usize = 4096;

fn validate_path(path: &str) -> Result<(), SessionError> {
  if path.len() > MAX_PATH_BYTES || path.contains('\0') {
    return Err(SessionError::InvalidHistoryQuery(
      "metadata path exceeds 512 bytes or contains NUL".into(),
    ));
  }
  if !path.starts_with('$') {
    return Err(SessionError::InvalidHistoryQuery("metadata path must start with $".into()));
  }
  Ok(())
}
fn convert_filter(filter: HistoryFilter) -> Result<IndexFilter, SessionError> {
  // All callers (HTTP and history tools) go through here before occupying the storage worker.
  if filter.message_types.len() + filter.event_types.len() + filter.origins.len()
    > MAX_FILTER_CHOICES
    || filter.metadata.len() > MAX_METADATA_PREDICATES
  {
    return Err(SessionError::InvalidHistoryQuery("too many history filter conditions".into()));
  }
  if filter.event_types.iter().chain(&filter.tool_name).any(|name| name.len() > MAX_NAME_BYTES) {
    return Err(SessionError::InvalidHistoryQuery("history filter name exceeds 256 bytes".into()));
  }
  if filter.since.zip(filter.until).is_some_and(|(start, end)| start > end) {
    return Err(SessionError::InvalidHistoryQuery("since is later than until".into()));
  }
  let mut metadata = vec![];
  for condition in filter.metadata {
    metadata.push(match condition {
      MetadataFilter::Exists { path } => {
        validate_path(&path)?;
        MetadataCondition::Exists { path }
      }
      MetadataFilter::Equals { path, value } => {
        validate_path(&path)?;
        if value.is_array() || value.is_object() {
          return Err(SessionError::InvalidHistoryQuery(
            "metadata equality requires a scalar JSON value".into(),
          ));
        }
        if value.as_str().is_some_and(|s| s.len() > MAX_VALUE_BYTES) {
          return Err(SessionError::InvalidHistoryQuery(
            "metadata string exceeds 4096 bytes".into(),
          ));
        }
        MetadataCondition::Equals { path, value: value.to_string() }
      }
    });
  }
  Ok(IndexFilter {
    item_kind: filter.kind.map(|kind| kind.as_str().into()),
    message_types: filter.message_types.into_iter().map(|kind| kind.as_str().into()).collect(),
    event_types: filter.event_types,
    origins: filter.origins.into_iter().map(|origin| origin.as_str().into()).collect(),
    since: filter.since.map(|time| time.0),
    until: filter.until.map(|time| time.0),
    generation: filter.generation.map(|id| id.0 as u64),
    model_call: filter.model_call_id.map(|id| id.0),
    tool_name: filter.tool_name,
    metadata,
  })
}

const PREVIEW_CHARS: usize = 120;

fn truncate_preview(raw: &str) -> String {
  let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
  let mut chars = collapsed.chars();
  let mut out: String = chars.by_ref().take(PREVIEW_CHARS).collect();
  if chars.next().is_some() {
    out.push('…');
  }
  out
}

fn content_preview(blocks: &[crate::protocol::ContentBlock]) -> String {
  use crate::protocol::ContentBlock;
  let joined = blocks
    .iter()
    .map(|block| match block {
      ContentBlock::Text { text } => text.as_str(),
      ContentBlock::Image { .. } | ContentBlock::ImageRef { .. } => "[image]",
      ContentBlock::Media { .. } | ContentBlock::MediaRef { .. } => "[media]",
    })
    .collect::<Vec<_>>()
    .join(" ");
  truncate_preview(&joined)
}

fn record_preview(
  tx: &Transaction<'_>,
  entries: &crate::storage::ListId,
  events: &crate::storage::ListId,
  record: &HistoryRecord,
) -> Result<String, SessionError> {
  use crate::protocol::Message;
  use crate::session::{Entry, SessionEvent};
  match record.item {
    HistoryItem::Message(id) => {
      let Some(entry) = tx.get_item_uncached::<Entry>(entries, id.0 as u64)? else {
        return Ok(String::new());
      };
      Ok(match &entry.message {
        Message::User { content, .. }
        | Message::Assistant { content, .. }
        | Message::System { content, .. }
        | Message::Developer { content, .. } => content_preview(content),
        Message::ToolUse { name, arguments, .. } => {
          truncate_preview(&format!("{name} {arguments}"))
        }
        Message::ToolResult { name, content, .. } => {
          let body = crate::protocol::model_use::tool::tool_result_text(content);
          truncate_preview(&format!("{name}: {body}"))
        }
        Message::Reasoning { plaintext, .. } => truncate_preview(plaintext),
        Message::UpstreamCompaction { .. } => "[upstream compaction]".into(),
      })
    }
    HistoryItem::Event(id) => {
      let Some(event) = tx.get_item_uncached::<SessionEvent>(events, id.0)? else {
        return Ok(String::new());
      };
      Ok(match &event {
        SessionEvent::ContextCompacted { previous, active, removed_entries, .. } => {
          format!("gen {} -> {} (-{} entries)", previous.0, active.0, removed_entries)
        }
        SessionEvent::ToolStarted(call) | SessionEvent::ToolFinished { call, .. } => {
          truncate_preview(&call.name)
        }
        SessionEvent::Application(value) => {
          let kind = value["type"].as_str().unwrap_or("application");
          let detail = value["command"]
            .as_str()
            .or_else(|| value["tool"].as_str())
            .or_else(|| value["name"].as_str());
          match detail {
            Some(detail) => truncate_preview(&format!("{kind}: {detail}")),
            None => kind.to_owned(),
          }
        }
        _ => event.type_name().to_owned(),
      })
    }
  }
}
