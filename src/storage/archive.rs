//! Bounded keyset reads of authoritative rows. No compression runs on the database worker.
use super::StorageError;
use rusqlite::{Connection, OpenFlags, params};
use std::path::Path;
pub struct ArchiveReader {
  db: Connection,
  key: String,
}
impl ArchiveReader {
  pub fn open(path: &Path, key: String) -> Result<Self, StorageError> {
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    let present: bool =
      db.query_row("SELECT EXISTS(SELECT 1 FROM wish_objects WHERE name=?)", [&key], |r| r.get(0))?;
    if !present {
      return Err(StorageError::NotFound(key));
    }
    Ok(Self { db, key })
  }
  pub fn version(&self) -> Result<u32, StorageError> {
    Ok(self.db.query_row("PRAGMA user_version", [], |r| r.get(0))?)
  }
  pub fn objects(&self, after: &str) -> Result<Vec<(String, String, Vec<u8>)>, StorageError> {
    let mut q=self.db.prepare("SELECT name,kind,value FROM wish_objects WHERE (name=?1 OR (name>=?2 AND name<?3)) AND name>?4 ORDER BY name LIMIT 64")?;
    let mut rows =
      q.query(params![self.key, format!("{}/", self.key), format!("{}0", self.key), after])?;
    let mut out = vec![];
    let mut size = 0;
    while let Some(row) = rows.next()? {
      let raw: Vec<u8> = row.get(2)?;
      size += raw.len();
      out.push((row.get(0)?, row.get(1)?, raw));
      if size >= 262144 {
        break;
      }
    }
    Ok(out)
  }
  pub fn lists(&self) -> Result<Vec<(i64, String, String, i64)>, StorageError> {
    let mut q=self.db.prepare("SELECT k.id,k.name,l.kind,l.length FROM wish_list_keys k JOIN wish_lists l USING(name) WHERE k.name>=? AND k.name<? ORDER BY k.name")?;
    Ok(
      q.query_map(params![format!("{}/", self.key), format!("{}0", self.key)], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
      })?
      .collect::<Result<_, _>>()?,
    )
  }
  pub fn items(
    &self,
    list: i64,
    start: u64,
    end: u64,
  ) -> Result<Vec<(u64, Vec<u8>)>, StorageError> {
    let mut q=self.db.prepare("SELECT position,value FROM wish_items WHERE list=? AND position>=? AND position<=? ORDER BY position LIMIT 256")?;
    let mut rows = q.query(params![list, start as i64, end as i64])?;
    let mut out = vec![];
    let mut size = 0;
    while let Some(row) = rows.next()? {
      let raw: Vec<u8> = row.get(1)?;
      size += raw.len();
      out.push((row.get::<_, i64>(0)? as u64, raw));
      if size >= 262144 {
        break;
      }
    }
    Ok(out)
  }
}

/// Archive list keys are physical row IDs in the source database. The inverse path allocates
/// fresh ones; list names, lengths and all logical positions (including releases) are stable.
#[derive(Default, Clone)]
pub(crate) struct ArchiveRows {
  pub objects: Vec<(String, String, Vec<u8>)>,
  pub lists: std::collections::BTreeMap<String, ArchiveList>,
}
#[derive(Clone)]
pub(crate) struct ArchiveList {
  pub kind: String,
  pub length: u64,
  pub items: Vec<Vec<u8>>,
}

impl super::Transaction<'_> {
  pub(crate) fn archive_namespace_exists(&self, key: &str) -> Result<bool, StorageError> {
    let from = format!("{key}/");
    let to = format!("{key}0");
    Ok(self.sql.query_row(
      "SELECT EXISTS(SELECT 1 FROM wish_objects WHERE name=?1 OR (name>=?2 AND name<?3)
        UNION ALL SELECT 1 FROM wish_lists WHERE name=?1 OR (name>=?2 AND name<?3)
        UNION ALL SELECT 1 FROM wish_list_keys WHERE name=?1 OR (name>=?2 AND name<?3))",
      params![key, from, to],
      |r| r.get(0),
    )?)
  }
  pub(crate) fn insert_archive_rows(
    &mut self,
    key: &str,
    rows: ArchiveRows,
  ) -> Result<(), StorageError> {
    if self.archive_namespace_exists(key)? {
      return Err(StorageError::AlreadyExists(key.into()));
    }
    for (name, kind, value) in rows.objects {
      self.sql.execute(
        "INSERT INTO wish_objects(name,kind,value) VALUES(?,?,?)",
        params![name, kind, value],
      )?;
      self.dirty.insert(super::cache::CacheKey::Object(name));
    }
    for (name, list) in rows.lists {
      // Settlement reads these raw inserts before commit; never serve or publish shared
      // item/page cache entries for them, including when a later member rolls back.
      self.dirty_lists.insert(name.clone());
      self.sql.execute(
        "INSERT INTO wish_lists(name,kind,length) VALUES(?,?,?)",
        params![name, list.kind, list.length as i64],
      )?;
      self.sql.execute("INSERT INTO wish_list_keys(name) VALUES(?)", [&name])?;
      let id = self.sql.last_insert_rowid();
      let mut insert =
        self.sql.prepare("INSERT INTO wish_items(list,position,value) VALUES(?,?,?)")?;
      for (position, bytes) in list.items.into_iter().enumerate() {
        insert.execute(params![id, position as i64, bytes])?;
      }
    }
    Ok(())
  }
}
