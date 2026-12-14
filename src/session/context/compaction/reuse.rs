//! Carry a proved source prefix into the next standby inside context publication.
//! Use the existing summary events, not token estimates or a second durable span index.
use crate::{
  session::{
    EntryId, EntryOrigin, Generation, GenerationId, HistoryItem, HistoryRecord, SessionError,
    SessionEvent, persistence::SessionTransaction,
  },
  storage::history_index::{IndexFilter, IndexPage},
};

impl SessionTransaction<'_, '_> {
  pub(in crate::session::context) fn standby_prefix(
    &mut self,
    active: &Generation,
    source: &[EntryId],
    common: usize,
    boundaries: &[usize],
  ) -> Result<Option<(Vec<EntryId>, usize)>, SessionError> {
    if common as u64 <= active.compaction_cursor {
      return Ok(None);
    }
    let standby = self.load_generation(self.record.standby)?;
    let Some(end) = standby.summarized_end(active) else { return Ok(None) };
    if end > source.len() as u64 || end <= active.compaction_cursor {
      return Ok(None);
    }
    let mut ids: Vec<_> =
      self.store.read_from::<EntryId>(&standby.entries, 0)?.into_iter().map(|id| *id).collect();
    let raw = ids.iter().zip(source).take_while(|(a, b)| a == b).count();
    if raw >= common
      || (raw as u64) < active.compaction_cursor
      || standby.compaction_cursor != ids.len() as u64
    {
      return Ok(None);
    }
    // Positions before `raw` are copied verbatim (fixed entries and promoted
    // summaries). Each following ID must prove the next contiguous source span.
    let mut covered = raw;
    let mut keep = None;
    for (index, id) in ids.iter().enumerate().skip(raw) {
      let Some((generation, start, stop)) = self.summary_span(*id)? else { break };
      if start != covered as u64 || stop <= start || stop > end || stop > common as u64 {
        break;
      }
      // A host can also prepare an arbitrary replacement list. A summary from a
      // previous generation must still describe exactly these immutable entries.
      if generation != active.id {
        let origin = self.load_generation(generation)?;
        let original =
          self.store.read_page::<EntryId>(&origin.entries, start, (stop - start) as usize)?;
        if original.items.iter().map(|id| **id).ne(source[covered..stop as usize].iter().copied()) {
          break;
        }
      }
      covered = stop as usize;
      if boundaries.binary_search(&covered).is_ok() {
        keep = Some((index + 1, covered));
      }
      if stop == end || covered == common {
        break;
      }
    }
    Ok(keep.map(|(len, end)| {
      ids.truncate(len);
      (ids, end)
    }))
  }

  // A reused entry still points to its original logical call, even across many
  // edits. Query that call's index only. Pruned provenance is a cache miss.
  fn summary_span(
    &mut self,
    id: EntryId,
  ) -> Result<Option<(GenerationId, u64, u64)>, SessionError> {
    let entry = self.load_entry(id)?;
    if entry.origin != EntryOrigin::Summary {
      return Ok(None);
    }
    let Some(call) = entry.model_call_id else { return Ok(None) };
    let history = &self.record.history;
    let end = self.store.list_len::<HistoryRecord>(history)?;
    let hits = self.store.query_history_index(
      history,
      IndexFilter { model_call: Some(call.0), ..Default::default() },
      IndexPage { end, after: None, newest_first: true, limit: 1 },
    )?;
    if let Some(hit) = hits.first()
      && let Some(record) = self.store.get_item::<HistoryRecord>(history, hit.sequence)?
      && let HistoryItem::Event(event) = record.item
      && let SessionEvent::CompactionSummary { entry, generation, source_start, source_end } =
        *self.load_event(event)?
      && entry == id
    {
      return Ok(Some((generation, source_start, source_end)));
    }
    Ok(None)
  }
}
