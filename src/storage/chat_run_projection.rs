//! Durable per-incarnation completion state and dirty projection bit. It is not in portable
//! archive rows; deleting the engine header removes it even when a projection is still pending.
use super::{Storage, StorageError, Transaction};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UnseenCompletion {
  pub sequence: u64,
  pub token: uuid::Uuid,
}

pub(super) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS wish_chat_run_projection (
  owner TEXT PRIMARY KEY REFERENCES wish_objects(name) ON DELETE CASCADE,
  sequence INTEGER NOT NULL, token TEXT, value BLOB NOT NULL, dirty INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS wish_chat_run_dirty ON wish_chat_run_projection(owner) WHERE dirty=1;";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub(crate) struct ChatRunProjection {
  pub(crate) run: LastRun,
  pub(crate) unseen: Option<UnseenCompletion>,
}
impl ChatRunProjection {
  fn token(self) -> Option<String> {
    self.unseen.map(|mark| mark.token.to_string())
  }
  fn sequence(self) -> Result<i64, StorageError> {
    i64::try_from(self.run.sequence).map_err(|_| StorageError::InvalidRange)
  }
}

impl Transaction<'_> {
  pub(crate) fn stage_chat_run_projection(
    &mut self,
    owner: &str,
    projection: ChatRunProjection,
  ) -> Result<(), StorageError> {
    self.sql.execute(
      "INSERT INTO wish_chat_run_projection(owner,sequence,token,value,dirty) VALUES(?1,?2,?3,?4,1)
       ON CONFLICT(owner) DO UPDATE SET sequence=excluded.sequence,token=excluded.token,value=excluded.value,dirty=1",
      params![owner, projection.sequence()?, projection.token(), serde_json::to_vec(&projection)?],
    )?;
    Ok(())
  }
  fn chat_run_projection(
    &self,
    key: &str,
    dirty_only: bool,
  ) -> Result<Option<ChatRunProjection>, StorageError> {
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
  pub(crate) fn chat_run_dirty_page(&self, after: String) -> Result<Vec<String>, StorageError> {
    self.rehearse(move |tx| {
      let mut query = tx.sql.prepare(
        "SELECT owner FROM wish_chat_run_projection WHERE dirty=1 AND owner > ?1 ORDER BY owner LIMIT 64",
      )?;
      Ok(query.query_map([after], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?)
    })
  }
  pub(crate) fn chat_run_projection(
    &self,
    key: String,
    dirty_only: bool,
  ) -> Result<Option<ChatRunProjection>, StorageError> {
    self.rehearse(move |tx| tx.chat_run_projection(&key, dirty_only))
  }
  pub(crate) fn see_completion(
    &self,
    key: String,
    mark: UnseenCompletion,
  ) -> Result<Option<ChatRunProjection>, StorageError> {
    self.transaction_with_sync(true, move |tx| {
      let Some(mut projection) = tx.chat_run_projection(&key, false)? else { return Ok(None) };
      if projection.unseen != Some(mark) {
        return Ok(None);
      }
      projection.unseen = None;
      tx.stage_chat_run_projection(&key, projection)?;
      Ok(Some(projection))
    })
  }
  /// A normal publication or repair acknowledges only the exact state it published. In
  /// particular a delayed completion publication cannot acknowledge an unseen→seen transition.
  pub(crate) fn ack_chat_run(
    &self,
    key: String,
    projection: ChatRunProjection,
  ) -> Result<(), StorageError> {
    self.transaction(move |tx| {
      tx.sql.execute("UPDATE wish_chat_run_projection SET dirty=0 WHERE owner=?1 AND sequence=?2 AND token IS ?3 AND dirty=1",
        params![key, projection.sequence()?, projection.token()])?;
      Ok(())
    })
  }
}
