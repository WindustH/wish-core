//! Folders: how the user arranges the list, the way a file system arranges files. Every session,
//! and folder names the folder it is in - `folder` for sessions, `parent` for
//! folders, none for the root - and a folder's listing is read along the index on that pointer,
//! so it costs what the folder holds, never what the whole list does. Moving anything changes that
//! one pointer, as renaming a file moves it; recursive removal commits the whole subtree together.
//! Pinned entries come first in their folder.
use super::ManagementStore;
use crate::storage::repository_error::RepositoryError;
use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};

/// A persisted folder and its placement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FolderRecord {
  pub id: String,
  pub name: String,
  /// The folder it is in; none for the root.
  pub parent: Option<String>,
  pub pinned: bool,
  pub created_at: u64,
}

/// A consistent snapshot for packaging and for the final compare-and-delete transaction.
#[derive(PartialEq, Serialize, Deserialize)]
pub struct FolderTree {
  pub root: String,
  pub folders: Vec<FolderRecord>,
  pub sessions: Vec<FolderMember>,
}
#[derive(PartialEq, Serialize, Deserialize)]
pub struct FolderMember {
  pub id: String,
  pub folder: String,
  pub pinned: bool,
}

impl FolderTree {
  pub fn revision(&self) -> Result<String, RepositoryError> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    serde_json::to_writer(crate::utils::DigestWriter(&mut digest), self)
      .map_err(RepositoryError::internal)?;
    Ok(hex::encode(digest.finalize()))
  }
}
fn read_tree(db: &rusqlite::Connection, root: &str) -> Result<FolderTree, RepositoryError> {
  const TREE: &str = "WITH RECURSIVE tree(id) AS (SELECT id FROM folders WHERE id=?1 UNION SELECT f.id FROM folders f JOIN tree ON f.parent=tree.id)";
  let mut folders = db.prepare(&format!("{TREE} SELECT f.id,name,parent,pinned,created_at FROM folders f JOIN tree USING(id) ORDER BY f.id"))?;
  let folders: Vec<_> = folders.query_map([root], folder_row)?.collect::<Result<_, _>>()?;
  if folders.is_empty() {
    return Err(RepositoryError::Missing);
  }
  let mut sessions = db.prepare(&format!("{TREE} SELECT s.id,s.folder,s.pinned FROM sessions s JOIN tree ON s.folder=tree.id ORDER BY s.id"))?;
  let sessions = sessions
    .query_map([root], |r| {
      Ok(FolderMember { id: r.get(0)?, folder: r.get(1)?, pinned: r.get(2)? })
    })?
    .collect::<Result<_, _>>()?;
  Ok(FolderTree { root: root.to_owned(), folders, sessions })
}

/// The tables that hold the list's entries, and the column naming the folder each is in.
const ENTRIES: [(&str, &str); 2] = [("sessions", "folder"), ("folders", "parent")];

impl ManagementStore {
  pub fn create_folder(&self, folder: &FolderRecord) -> Result<(), RepositoryError> {
    let db = self.lock()?;
    if let Some(parent) = &folder.parent {
      require_folder(&db, parent)?;
    }
    db.execute(
      "INSERT INTO folders(id,name,parent,pinned,created_at) VALUES(?1,?2,?3,?4,?5)",
      params![folder.id, folder.name, folder.parent, folder.pinned, folder.created_at as i64],
    )?;
    Ok(())
  }
  pub fn folder(&self, id: &str) -> Result<Option<FolderRecord>, RepositoryError> {
    Ok(
      self
        .lock()?
        .query_row(
          "SELECT id,name,parent,pinned,created_at FROM folders WHERE id=?1",
          [id],
          folder_row,
        )
        .optional()?,
    )
  }
  /// Every folder, by name: few enough to choose a place from.
  pub fn folders(&self) -> Result<Vec<FolderRecord>, RepositoryError> {
    let db = self.lock()?;
    let mut statement = db.prepare(
      "SELECT id,name,parent,pinned,created_at FROM folders ORDER BY name COLLATE NOCASE, id",
    )?;
    Ok(statement.query_map([], folder_row)?.collect::<Result<_, _>>()?)
  }
  pub fn rename_folder(&self, id: &str, name: &str) -> Result<(), RepositoryError> {
    let changed = self.lock()?.execute("UPDATE folders SET name=?2 WHERE id=?1", [id, name])?;
    if changed == 0 {
      return Err(RepositoryError::not_found());
    }
    Ok(())
  }
  pub fn folder_tree(&self, id: &str) -> Result<FolderTree, RepositoryError> {
    read_tree(&*self.lock()?, id)
  }

  /// Concurrent moves, additions and renames invalidate the snapshot before anything is removed.
  pub fn release_folder(
    &self,
    tree: &FolderTree,
    releases: &[(&str, &super::archives::PendingRelease)],
    archive: Option<&serde_json::Value>,
  ) -> Result<(), RepositoryError> {
    let mut db = self.lock()?;
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if &read_tree(&tx, &tree.root)? != tree
      || !tree
        .sessions
        .iter()
        .map(|member| member.id.as_str())
        .eq(releases.iter().map(|(id, _)| *id))
    {
      return Err(RepositoryError::FolderContentsChanged);
    }
    super::archives::require_no_external_children(&tx, releases.iter().map(|(id, _)| *id))?;
    if let Some(manifest) = archive {
      super::archives::insert(&tx, manifest, None)?;
    }
    for (id, journal) in releases {
      super::archives::journal_delete(&tx, id, journal)?;
    }
    for folder in &tree.folders {
      tx.execute("DELETE FROM folders WHERE id=?", [&folder.id])?;
    }
    tx.commit()?;
    Ok(())
  }

  /// Moves sessions and folders, by id, into `folder` (none for the root), together or
  /// not at all. A folder cannot go into itself or into one inside it.
  pub fn place(&self, ids: &[String], folder: Option<&str>) -> Result<(), RepositoryError> {
    let mut db = self.lock()?;
    let tx = db.transaction()?;
    if let Some(folder) = folder {
      require_folder(&tx, folder)?;
    }
    for id in ids {
      require_list_entry(&tx, id)?;
      if let Some(folder) = folder
        && is_folder(&tx, id)?
        && within(&tx, folder, id)?
      {
        return Err(RepositoryError::invalid("a folder cannot go into itself"));
      }
      let moved = ENTRIES.iter().try_fold(0, |moved, (table, column)| {
        tx.execute(&format!("UPDATE {table} SET {column}=?2 WHERE id=?1"), params![id, folder])
          .map(|changed| moved + changed)
      })?;
      if moved == 0 {
        return Err(RepositoryError::invalid(format!("nothing in the list is `{id}`")));
      }
    }
    tx.commit()?;
    Ok(())
  }
  /// Pins sessions and folders, by id, to the top of their folders, or unpins them.
  pub fn pin(&self, ids: &[String], pinned: bool) -> Result<(), RepositoryError> {
    let mut db = self.lock()?;
    let tx = db.transaction()?;
    for id in ids {
      require_list_entry(&tx, id)?;
      let changed = ENTRIES.iter().try_fold(0, |changed, (table, _)| {
        tx.execute(&format!("UPDATE {table} SET pinned=?2 WHERE id=?1"), params![id, pinned])
          .map(|count| changed + count)
      })?;
      if changed == 0 {
        return Err(RepositoryError::invalid(format!("nothing in the list is `{id}`")));
      }
    }
    tx.commit()?;
    Ok(())
  }
  /// The folder a session is in; none for the root, or for what is not there.
  pub fn folder_of(&self, id: &str) -> Result<Option<String>, RepositoryError> {
    let db = self.lock()?;
    let found: Option<Option<String>> =
      db.query_row("SELECT folder FROM sessions WHERE id=?1", [id], |row| row.get(0)).optional()?;
    Ok(found.flatten())
  }
}

/// How many entries a folder shows by default. Child sessions are reached through their parent,
/// not counted in the folder listing.
pub(super) fn folder_size(db: &rusqlite::Connection, id: &str) -> rusqlite::Result<u64> {
  db.query_row(
    "SELECT (SELECT count(*) FROM folders WHERE parent=?1) + \
     (SELECT count(*) FROM sessions WHERE folder=?1 AND parent_id IS NULL)",
    [id],
    |row| row.get::<_, i64>(0).map(|count| count as u64),
  )
}

pub(super) fn folder_row(row: &Row) -> rusqlite::Result<FolderRecord> {
  Ok(FolderRecord {
    id: row.get(0)?,
    name: row.get(1)?,
    parent: row.get(2)?,
    pinned: row.get(3)?,
    created_at: row.get::<_, i64>(4)? as u64,
  })
}
fn require_list_entry(tx: &Transaction, id: &str) -> Result<(), RepositoryError> {
  if tx.query_row(
    "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=? AND parent_id IS NOT NULL)",
    [id],
    |r| r.get::<_, bool>(0),
  )? {
    return Err(RepositoryError::invalid(
      "a subagent belongs to its parent session; detach it before moving or pinning it in a folder",
    ));
  }
  Ok(())
}
fn is_folder(db: &rusqlite::Connection, id: &str) -> rusqlite::Result<bool> {
  Ok(db.query_row("SELECT 1 FROM folders WHERE id=?1", [id], |_| Ok(())).optional()?.is_some())
}
pub(super) fn require_folder(db: &rusqlite::Connection, id: &str) -> Result<(), RepositoryError> {
  if !is_folder(db, id)? {
    return Err(RepositoryError::invalid(format!("no folder `{id}`")));
  }
  Ok(())
}
/// Whether `folder` is `ancestor` or inside it, found by climbing parents as a path is resolved.
fn within(tx: &Transaction, folder: &str, ancestor: &str) -> rusqlite::Result<bool> {
  tx.query_row(
    "WITH RECURSIVE up(id) AS (SELECT ?1 UNION SELECT parent FROM folders JOIN up ON folders.id=up.id WHERE parent IS NOT NULL) \
     SELECT 1 FROM up WHERE id=?2",
    [folder, ancestor],
    |_| Ok(()),
  )
  .optional()
  .map(|found| found.is_some())
}
