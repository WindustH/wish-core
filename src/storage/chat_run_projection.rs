//! Durable outbox for an application projection committed with the last run. The SQL
//! names are part of the existing on-disk format. No projection is needed to run an agent.
use super::{Storage, StorageError, Transaction};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRunOutcome {
  Completed,
  Interrupted,
  Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LastRun {
  pub sequence: u64,
  pub outcome: ChatRunOutcome,
}

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS wish_chat_run_projection (
  owner TEXT PRIMARY KEY REFERENCES wish_objects(name) ON DELETE CASCADE,
  sequence INTEGER NOT NULL, token TEXT, value BLOB NOT NULL, dirty INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS wish_chat_run_dirty ON wish_chat_run_projection(owner) WHERE dirty=1;";

/// A serialized application value. The revision is the run sequence and an optional
/// version token. Change the token on each update so stale acknowledgements cannot win.
pub trait RunProjection: Serialize + DeserializeOwned + Send + 'static {
  fn revision(&self) -> (u64, Option<String>);
}

fn revision(value: &impl RunProjection) -> Result<(i64, Option<String>), StorageError> {
  let (sequence, token) = value.revision();
  Ok((i64::try_from(sequence).map_err(|_| StorageError::InvalidRange)?, token))
}

impl Transaction<'_> {
  pub(crate) fn stage_chat_run_projection(
    &mut self,
    owner: &str,
    projection: &impl RunProjection,
  ) -> Result<(), StorageError> {
    let (sequence, token) = revision(projection)?;
    self.sql.execute(
      "INSERT INTO wish_chat_run_projection(owner,sequence,token,value,dirty) VALUES(?1,?2,?3,?4,1)
       ON CONFLICT(owner) DO UPDATE SET sequence=excluded.sequence,token=excluded.token,value=excluded.value,dirty=1",
      params![owner, sequence, token, serde_json::to_vec(projection)?],
    )?;
    Ok(())
  }
  fn chat_run_projection<T: RunProjection>(
    &self,
    key: &str,
    dirty_only: bool,
  ) -> Result<Option<T>, StorageError> {
    let raw = self
      .sql
      .query_row(
        "SELECT value FROM wish_chat_run_projection WHERE owner=?1 AND (dirty=1 OR NOT ?2)",
        params![key, dirty_only],
        |row| row.get::<_, Vec<u8>>(0),
      )
      .optional()?;
    Ok(raw.map(|value| serde_json::from_slice(&value)).transpose()?)
  }
}

impl Storage {
  pub fn chat_run_dirty_page(&self, after: String) -> Result<Vec<String>, StorageError> {
    self.rehearse(move |tx| {
      let mut query = tx.sql.prepare(
        "SELECT owner FROM wish_chat_run_projection WHERE dirty=1 AND owner > ?1 ORDER BY owner LIMIT 64",
      )?;
      Ok(query.query_map([after], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?)
    })
  }
  pub fn chat_run_projection<T: RunProjection>(
    &self,
    key: String,
    dirty_only: bool,
  ) -> Result<Option<T>, StorageError> {
    self.rehearse(move |tx| tx.chat_run_projection(&key, dirty_only))
  }
  /// Atomically publish a revised projection, or do nothing if the predicate rejects it.
  pub fn update_run_projection<T: RunProjection>(
    &self,
    key: String,
    update: impl FnOnce(&mut T) -> bool + Send + 'static,
  ) -> Result<Option<T>, StorageError> {
    self.transaction_with_sync(true, move |tx| {
      let Some(mut projection) = tx.chat_run_projection(&key, false)? else { return Ok(None) };
      let previous = revision(&projection)?;
      if !update(&mut projection) {
        return Ok(None);
      }
      let next = revision(&projection)?;
      if next.0 != previous.0 || next.1 == previous.1 {
        return Err(StorageError::InvalidRange);
      }
      tx.stage_chat_run_projection(&key, &projection)?;
      Ok(Some(projection))
    })
  }
  /// Acknowledge only the exact revision that the caller published.
  pub fn ack_chat_run(
    &self,
    key: String,
    projection: &impl RunProjection,
  ) -> Result<(), StorageError> {
    let (sequence, token) = revision(projection)?;
    self.transaction(move |tx| {
      tx.sql.execute("UPDATE wish_chat_run_projection SET dirty=0 WHERE owner=?1 AND sequence=?2 AND token IS ?3 AND dirty=1",
        params![key, sequence, token])?;
      Ok(())
    })
  }
}
