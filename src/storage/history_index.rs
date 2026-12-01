//! The index of session history: a row per history record with the structured fields it is
//! filtered by. The session layer extracts the fields; the SQL stays here, including what
//! deleting and measuring lists does to the index.
mod query;
mod schema;
use super::{ListId, NamespaceUsage, StorageError, Transaction};
pub(crate) use query::{IndexFilter, IndexHit, IndexPage, MetadataCondition};
use rusqlite::params;
use std::collections::BTreeMap;

pub(crate) use schema::create_schema;

#[derive(Default)]
pub(crate) struct IndexRow {
  pub sequence: u64,
  pub recorded_at: u64,
  pub generation: u64,
  pub item_kind: &'static str,
  pub message_type: Option<&'static str>,
  pub event_type: Option<&'static str>,
  pub origin: Option<&'static str>,
  pub model_call: Option<u64>,
  pub tool_name: Option<String>,
  pub metadata: String,
}
pub(crate) struct ReplyIndexHit {
  pub input: u64,
  pub finish: Option<u64>,
  pub reply: Option<u64>,
  pub metadata: String,
}
impl Transaction<'_> {
  pub(crate) fn recent_message_sequences(
    &self,
    list: &ListId,
  ) -> Result<Vec<(u64, String, u64)>, StorageError> {
    let mut query = self.sql.prepare(
      "SELECT sequence,message_type,recorded_at FROM wish_history_index
       WHERE list=(SELECT id FROM wish_list_keys WHERE name=?) AND item_kind='message'
       AND message_type IN ('user','assistant') ORDER BY sequence DESC LIMIT 6",
    )?;
    let rows = query.query_map([&list.0], |row| {
      Ok((row.get::<_, i64>(0)? as u64, row.get::<_, String>(1)?, row.get::<_, i64>(2)? as u64))
    })?;
    let mut rows = rows.collect::<Result<Vec<_>, _>>()?;
    rows.reverse();
    Ok(rows)
  }

  /// Read only indexed metadata carrying a requested field, without materializing message bodies.
  pub(crate) fn history_metadata(
    &self,
    list: &ListId,
    message_type: &str,
    field: &str,
  ) -> Result<Vec<String>, StorageError> {
    let mut query = self.sql.prepare("SELECT metadata FROM wish_history_index WHERE list=(SELECT id FROM wish_list_keys WHERE name=?1) AND message_type=?2 AND json_type(metadata,?3) IS NOT NULL")?;
    Ok(
      query
        .query_map(params![list.0, message_type, field], |row| row.get(0))?
        .collect::<Result<_, _>>()?,
    )
  }
  /// Bounded indexed lookups in one snapshot. Return input metadata without loading
  /// user message bodies; the session layer interprets completion outcomes.
  pub(crate) fn reply_history_index(
    &self,
    list: &ListId,
    source: &str,
    end: u64,
    before: u64,
    limit: usize,
  ) -> Result<Vec<ReplyIndexHit>, StorageError> {
    let mut statement = self.sql.prepare(
      "WITH inputs AS MATERIALIZED (
        SELECT list, sequence, metadata FROM wish_history_index
        WHERE list=(SELECT id FROM wish_list_keys WHERE name=?1)
          AND sequence < ?2 AND sequence < ?3 AND message_type='user'
          AND json_type(metadata, ?4) IS NOT NULL
        ORDER BY sequence DESC LIMIT ?5
      ), finishes AS MATERIALIZED (
        SELECT inputs.*, (SELECT sequence FROM wish_history_index f
          WHERE f.list=inputs.list AND f.sequence>inputs.sequence AND f.sequence<?2
            AND f.item_kind='event' AND f.event_type='Finished'
          ORDER BY f.sequence LIMIT 1) AS finish FROM inputs
      )
      SELECT sequence, finish, (SELECT sequence FROM wish_history_index a
        WHERE a.list=finishes.list AND a.sequence>finishes.sequence AND a.sequence<finishes.finish
          AND a.message_type='assistant' AND a.origin='Model'
        ORDER BY a.sequence DESC LIMIT 1), metadata FROM finishes ORDER BY sequence DESC",
    )?;
    let rows = statement.query_map(
      params![
        list.0,
        to_integer(end)?,
        to_integer(before)?,
        format!("$.custom.reply_sources.{source}"),
        limit as i64,
      ],
      |row| {
        Ok(ReplyIndexHit {
          input: row.get::<_, i64>(0)? as u64,
          finish: row.get::<_, Option<i64>>(1)?.map(|value| value as u64),
          reply: row.get::<_, Option<i64>>(2)?.map(|value| value as u64),
          metadata: row.get(3)?,
        })
      },
    )?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
  }
  /// The latest model assistant sequence strictly between `after` and `before`.
  pub(crate) fn previous_model_assistant(
    &self,
    list: &ListId,
    after: u64,
    before: u64,
  ) -> Result<Option<u64>, StorageError> {
    use rusqlite::OptionalExtension;
    let sequence: Option<i64> = self
      .sql
      .query_row(
        "SELECT sequence FROM wish_history_index
         WHERE list=(SELECT id FROM wish_list_keys WHERE name=?1)
           AND sequence>?2 AND sequence<?3
           AND message_type='assistant' AND origin='Model'
         ORDER BY sequence DESC LIMIT 1",
        params![list.0, to_integer(after)?, to_integer(before)?],
        |row| row.get(0),
      )
      .optional()?;
    Ok(sequence.map(|value| value as u64))
  }
  /// Drop the index rows of `sequences` and return the bytes of metadata they held.
  pub(crate) fn prune_history_records(
    &self,
    list: &ListId,
    sequences: &[u64],
    apply: bool,
  ) -> Result<u64, StorageError> {
    let query = if apply {
      concat!(
        "DELETE FROM wish_history_index WHERE list=",
        list_key!(),
        " AND sequence=?2 RETURNING length(metadata)"
      )
    } else {
      concat!(
        "SELECT length(metadata) FROM wish_history_index WHERE list=",
        list_key!(),
        " AND sequence=?2"
      )
    };
    let mut statement = self.sql.prepare(query)?;
    let mut removed = 0;
    for sequence in sequences {
      let mut rows = statement.query(params![list.0, to_integer(*sequence)?])?;
      while let Some(row) = rows.next()? {
        removed += row.get::<_, i64>(0)?.max(0) as u64;
      }
    }
    Ok(removed)
  }

  pub(crate) fn index_history_record(
    &mut self,
    list: &ListId,
    row: &IndexRow,
  ) -> Result<(), StorageError> {
    let sequence = to_integer(row.sequence)?;
    let recorded_at = to_integer(row.recorded_at)?;
    let generation = to_integer(row.generation)?;
    let model_call = row.model_call.map(to_integer).transpose()?;
    self.sql.execute(concat!("INSERT INTO wish_history_index
      (list,sequence,recorded_at,generation,item_kind,message_type,event_type,origin,model_call,tool_name,metadata)
      VALUES (", list_key!(), ",?2,?3,?4,?5,?6,?7,?8,?9,?10,?11) ON CONFLICT(list,sequence) DO NOTHING"),
      params![list.0,sequence,recorded_at,generation,row.item_kind,row.message_type,row.event_type,
        row.origin,model_call,row.tool_name,row.metadata])?;
    Ok(())
  }

  /// The index rows of `list`, which is being deleted.
  pub(super) fn delete_history_rows(&self, list: &ListId) -> Result<(), StorageError> {
    self
      .sql
      .execute(concat!("DELETE FROM wish_history_index WHERE list=", list_key!()), [&list.0])?;
    Ok(())
  }
}

/// Adds to `usage` what the index holds for each child namespace: the bytes of its rows' metadata,
/// and its history records by message type. `child` is the SQL naming a list's child namespace
/// below `prefix`, parameter 1.
pub(super) fn measure_children(
  sql: &rusqlite::Connection,
  prefix: &str,
  child: &str,
  usage: &mut BTreeMap<String, NamespaceUsage>,
) -> Result<(), StorageError> {
  let mut statement = sql.prepare(&format!("SELECT {child}, sum(length(record.metadata)) FROM wish_history_index record JOIN wish_list_keys list ON list.id = record.list WHERE substr(name, 1, length(?1)) = ?1 GROUP BY 1"))?;
  let rows = statement
    .query_map([prefix], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)))?;
  for row in rows {
    let (name, bytes) = row?;
    usage.entry(name).or_default().bytes += bytes.unwrap_or(0).max(0) as u64;
  }
  let mut statement = sql.prepare(&format!(
    "SELECT {child}, record.message_type, count(*) FROM wish_history_index record JOIN wish_list_keys list ON list.id = record.list WHERE substr(name, 1, length(?1)) = ?1 AND record.message_type IS NOT NULL GROUP BY 1, 2"
  ))?;
  let rows = statement.query_map([prefix], |row| {
    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
  })?;
  for row in rows {
    let (name, kind, count) = row?;
    usage.entry(name).or_default().messages.insert(kind, count.max(0) as u64);
  }
  Ok(())
}

/// A position, time or id as SQLite's signed integer.
fn to_integer(value: u64) -> Result<i64, StorageError> {
  value.try_into().map_err(|_| StorageError::InvalidRange)
}
