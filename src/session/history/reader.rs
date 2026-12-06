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

impl SessionReader {
  /// Completed reply links from one bounded history snapshot. Several queued inputs
  /// may share a finish, which is loaded and decoded only once.
  pub fn reply_links(
    &self,
    source: String,
    cursor: Option<HistoryCursor>,
  ) -> Result<(Vec<serde_json::Value>, Option<HistoryCursor>), SessionError> {
    if source.is_empty()
      || source.len() > 100
      || !source.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
      || cursor.as_ref().is_some_and(|cursor| cursor.order != HistoryOrder::NewestFirst)
    {
      return Err(SessionError::InvalidHistoryQuery("invalid reply query".into()));
    }
    let reader = self.clone();
    self.storage.transaction(move |tx| {
      let end = match &cursor {
        Some(cursor) => cursor.end_sequence,
        None => tx.list_len::<HistoryRecord>(&reader.history)?,
      };
      let hits = tx.reply_history_index(
        &reader.history, &source, end, cursor.map_or(end, |cursor| cursor.after_sequence), 51,
      )?;
      let next = (hits.len() > 50).then(|| HistoryCursor {
        end_sequence: end, after_sequence: hits[49].input, order: HistoryOrder::NewestFirst,
      });
      let mut outcomes = std::collections::HashMap::new();
      let mut links = Vec::new();
      for hit in hits.into_iter().take(50) {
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
            if reader.is_visible_assistant(tx, seq)? {
              visible_reply = Some(seq);
              break;
            }
            candidate = tx.previous_model_assistant(&reader.history, hit.input, seq)?;
          }
          if let Some(reply) = visible_reply {
            let metadata: serde_json::Value =
              serde_json::from_str(&hit.metadata).map_err(StorageError::from)?;
            links.push(serde_json::json!({
              "input": hit.input,
              "reply": reply,
              "references": metadata["custom"]["reply_references"],
            }));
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
  /// Whether history `sequence` holds an Assistant message with visible body content
  /// (non-whitespace text or image blocks), matching the chat grouping rules.
  fn is_visible_assistant(
    &self,
    tx: &mut Transaction<'_>,
    sequence: u64,
  ) -> Result<bool, SessionError> {
    use crate::protocol::{ContentBlock, Message};
    let Some(record) = tx.get_item::<HistoryRecord>(&self.history, sequence)? else {
      return Ok(false);
    };
    let HistoryItem::Message(entry_id) = record.item else {
      return Ok(false);
    };
    let entry = load_entry(tx, &self.entries, entry_id)?;
    let Message::Assistant { content, .. } = &entry.message else {
      return Ok(false);
    };
    Ok(content.iter().any(|block| match block {
      ContentBlock::Text { text } => !text.trim().is_empty(),
      ContentBlock::Image { .. } | ContentBlock::ImageRef { .. } => true,
    }))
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
