//! Operation receipts, staging intents and irrevocable archive consumption. A receipt has no
//! foreign key to a package or live session: both may be gone when this operation is checked.
use super::{FolderRecord, ManagementStore, RepositoryError, archives};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

// Publication needs durable directory entries and an atomic no-replace rename of directories.
// Do not accept operations on platforms without those implementations.
pub(crate) const PLATFORM_SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos"));

pub(super) const SCHEMA: &str = "
CREATE INDEX IF NOT EXISTS session_releases_archive ON session_releases(json_extract(pending,'$.archive_id'));
CREATE TABLE IF NOT EXISTS archive_restore_ops(
  id TEXT PRIMARY KEY, archive_id TEXT NOT NULL, fingerprint TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN('in_progress','restored','failed')),
  targets TEXT NOT NULL, nonce TEXT NOT NULL, result TEXT, error TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS restore_active_archive ON archive_restore_ops(archive_id) WHERE state='in_progress';
CREATE TABLE IF NOT EXISTS archive_consumptions(
  archive_id TEXT PRIMARY KEY, request_id TEXT NOT NULL, sha256 TEXT NOT NULL, bytes INTEGER NOT NULL,
  cleanup TEXT NOT NULL CHECK(cleanup IN('pending','complete')));
CREATE INDEX IF NOT EXISTS archive_consumption_cleanup ON archive_consumptions(archive_id) WHERE cleanup='pending';
";

#[derive(Clone, Serialize, PartialEq, Eq)]
pub(crate) struct Placement {
  pub id: String,
  pub folder: Option<String>,
  pub parent: Option<String>,
  pub pinned: bool,
}
#[derive(Clone, Serialize, PartialEq, Eq)]
pub(crate) struct Destination {
  pub placements: Vec<Placement>,
  pub detach: BTreeSet<String>,
  // Bind the plan to the indexed identity of surviving external parents too.
  pub external: BTreeSet<(String, i64)>,
}
#[derive(Clone)]
pub(crate) struct RestoreIntent {
  pub request_id: String,
  pub archive_id: String,
  pub targets: Vec<String>,
  pub nonce: String,
}
#[derive(Clone)]
pub(crate) struct Consumption {
  pub archive_id: String,
  pub request_id: String,
  pub sha256: String,
  pub bytes: u64,
}

fn conflict(code: &'static str, message: &'static str) -> RepositoryError {
  RepositoryError::RestoreConflict(code, message)
}
fn occupied() -> RepositoryError {
  conflict("archive.restore_conflict", "At least one original destination ID is occupied")
}
fn relationship() -> RepositoryError {
  conflict(
    "archive.restore_relationship_conflict",
    "An external parent session is unavailable or no longer valid",
  )
}
fn stale() -> RepositoryError {
  conflict("archive.restore_preview_stale", "The restoration plan changed; review a new preview")
}
fn consumed() -> RepositoryError {
  conflict("archive.already_restored", "This archive has already been restored")
}
fn active() -> RepositoryError {
  conflict("archive.restore_in_progress", "A restoration for this archive is already in progress")
}
fn reused() -> RepositoryError {
  conflict(
    "archive.restore_request_conflict",
    "This request ID was accepted with different parameters",
  )
}
fn pending() -> RepositoryError {
  conflict("archive.release_pending", "The session release for this archive has not completed")
}

pub(super) fn is_consumed(db: &Connection, id: &str) -> Result<bool, RepositoryError> {
  Ok(db.query_row(
    "SELECT EXISTS(SELECT 1 FROM archive_consumptions WHERE archive_id=?)",
    [id],
    |r| r.get(0),
  )?)
}
fn is_active(db: &Connection, id: &str) -> Result<bool, RepositoryError> {
  Ok(db.query_row(
    "SELECT EXISTS(SELECT 1 FROM archive_restore_ops WHERE archive_id=? AND state='in_progress')",
    [id],
    |r| r.get(0),
  )?)
}
fn archive_source(db: &Connection, id: &str) -> Result<Value, RepositoryError> {
  if is_consumed(db, id)? {
    return Err(consumed());
  }
  let (manifest,release):(String,bool)=db.query_row(
    "SELECT manifest,pending IS NOT NULL OR EXISTS(SELECT 1 FROM session_releases WHERE json_extract(pending,'$.archive_id')=?1) FROM archives WHERE id=?1 AND expires IS NULL",[id],|r|Ok((r.get(0)?,r.get(1)?)),
  ).optional()?.ok_or(RepositoryError::Missing)?;
  if release {
    return Err(pending());
  }
  serde_json::from_str(&manifest).map_err(RepositoryError::internal)
}
fn record(
  db: &Connection,
  id: &str,
  check: Option<(&str, &str)>,
) -> Result<Option<Value>, RepositoryError> {
  let Some((archive,fingerprint,state,result,error,cleanup))=db.query_row(
    "SELECT r.archive_id,r.fingerprint,r.state,r.result,r.error,c.cleanup FROM archive_restore_ops r LEFT JOIN archive_consumptions c ON c.request_id=r.id AND c.archive_id=r.archive_id WHERE r.id=?",[id],
    |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,Option<String>>(3)?,r.get::<_,Option<String>>(4)?,r.get::<_,Option<String>>(5)?)),
  ).optional()? else {return Ok(None);};
  if check.is_some_and(|(expected, key)| expected != archive || key != fingerprint) {
    return Err(reused());
  }
  let value = |field: Option<String>| {
    field
      .map(|raw| serde_json::from_str::<Value>(&raw).map_err(RepositoryError::internal))
      .transpose()
  };
  Ok(Some(
    json!({"request_id":id,"archive_id":archive,"state":state,"cleanup":cleanup,"result":value(result)?,"error":value(error)?}),
  ))
}
fn destinations(
  db: &Connection,
  placements: &[Placement],
  folders: &[FolderRecord],
) -> Result<Destination, RepositoryError> {
  let folder_ids: BTreeSet<_> = folders.iter().map(|f| f.id.as_str()).collect();
  let members: BTreeSet<_> = placements.iter().map(|s| s.id.as_str()).collect();
  let all: BTreeSet<_> = members.union(&folder_ids).copied().collect();
  let mut detach = BTreeSet::new();
  let mut external = BTreeSet::new();
  for id in &all {
    let exists:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 UNION ALL SELECT 1 FROM folders WHERE id=?1)",[id],|r|r.get(0))?;
    if exists || archives::releasing(db, id)? {
      return Err(occupied());
    }
  }
  // Walking outward avoids a cycle through any existing descendant with a dangling parent.
  for (owner, original) in
    placements.iter().map(|s| (&s.id, &s.folder)).chain(folders.iter().map(|f| (&f.id, &f.parent)))
  {
    let Some(original) = original.as_deref().filter(|p| !folder_ids.contains(p)) else {
      continue;
    };
    let mut node = Some(original.to_owned());
    let mut seen = BTreeSet::new();
    while let Some(id) = node {
      if folder_ids.contains(id.as_str()) || !seen.insert(id.clone()) || seen.len() > 4096 {
        return Err(relationship());
      }
      let found: Option<(Option<String>, i64)> = db
        .query_row("SELECT parent,created_at FROM folders WHERE id=?", [&id], |r| {
          Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
      let Some((parent, created)) = found else {
        if id != original {
          return Err(relationship());
        }
        detach.insert(owner.clone());
        break;
      };
      external.insert((format!("folder:{id}"), created));
      node = parent;
    }
  }
  for placement in placements {
    let mut node = placement.parent.clone().filter(|id| !members.contains(id.as_str()));
    let mut seen = BTreeSet::new();
    while let Some(id) = node {
      if members.contains(id.as_str()) || !seen.insert(id.clone()) || seen.len() > 4096 {
        return Err(relationship());
      }
      let found:Option<(Option<String>,i64)>=db.query_row("SELECT parent_id,coalesce(json_extract(record,'$.session.created_at'),0) FROM sessions WHERE id=?",[&id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
      let (parent, created) = found.ok_or_else(relationship)?;
      external.insert((format!("session:{id}"), created));
      node = parent;
    }
  }
  Ok(Destination { placements: placements.to_vec(), detach, external })
}
impl ManagementStore {
  pub(crate) fn restore_source(&self, id: &str) -> Result<Value, RepositoryError> {
    archive_source(&*self.lock()?, id)
  }
  pub(crate) fn archive_consumed(&self, id: &str) -> Result<bool, RepositoryError> {
    is_consumed(&*self.lock()?, id)
  }
  pub(crate) fn restore_destination(
    &self,
    placements: &[Placement],
    folders: &[FolderRecord],
  ) -> Result<Destination, RepositoryError> {
    destinations(&*self.lock()?, placements, folders)
  }
  pub(crate) fn restore_status(&self, id: &str) -> Result<Value, RepositoryError> {
    record(&*self.lock()?, id, None)?.ok_or(RepositoryError::Missing)
  }
  /// Fast, indexed check before reading ZIP bytes. Repeat it in admission, under the SQL lock.
  pub(crate) fn restore_replay(
    &self,
    archive: &str,
    request: &str,
    fingerprint: &str,
  ) -> Result<Option<Value>, RepositoryError> {
    let db = self.lock()?;
    if let Some(replay) = record(&db, request, Some((archive, fingerprint)))? {
      return Ok(Some(replay));
    }
    if is_active(&db, archive)? {
      return Err(active());
    }
    if is_consumed(&db, archive)? {
      return Err(consumed());
    }
    Ok(None)
  }
  pub(crate) fn begin_restore(
    &self,
    intent: &RestoreIntent,
    fingerprint: &str,
    digest: &str,
    size: u64,
  ) -> Result<Option<Value>, RepositoryError> {
    let mut db = self.lock()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(replay) = record(&tx, &intent.request_id, Some((&intent.archive_id, fingerprint)))?
    {
      return Ok(Some(replay));
    }
    if is_active(&tx, &intent.archive_id)? {
      return Err(active());
    }
    verify_source(&tx, &intent.archive_id, digest, size)?;
    let targets = serde_json::to_string(&intent.targets).map_err(RepositoryError::internal)?;
    tx.execute("INSERT INTO archive_restore_ops(id,archive_id,fingerprint,state,targets,nonce) VALUES(?,?,?,'in_progress',?,?)",params![intent.request_id,intent.archive_id,fingerprint,targets,intent.nonce])?;
    tx.commit()?;
    Ok(None)
  }
  #[allow(clippy::too_many_arguments)]
  pub(crate) fn publish_restore(
    &self,
    intent: &RestoreIntent,
    digest: &str,
    size: u64,
    destination: &Destination,
    folders: &[FolderRecord],
    sessions: &[(String, Value)],
    result: &Value,
  ) -> Result<(), RepositoryError> {
    let mut db = self.lock()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    verify_source(&tx, &intent.archive_id, digest, size)?;
    if &destinations(&tx, &destination.placements, folders)? != destination {
      return Err(stale());
    }
    for folder in folders {
      let parent = folder.parent.as_deref().filter(|_| !destination.detach.contains(&folder.id));
      tx.execute(
        "INSERT INTO folders(id,name,parent,pinned,created_at) VALUES(?,?,?,?,?)",
        params![folder.id, folder.name, parent, folder.pinned, folder.created_at as i64],
      )?;
    }
    for (id, record) in sessions {
      let placement = destination
        .placements
        .iter()
        .find(|s| &s.id == id)
        .ok_or_else(|| RepositoryError::internal("restore placement missing"))?;
      let folder = placement.folder.as_deref().filter(|_| !destination.detach.contains(id));
      let updated = record["session"]["updated_at"]
        .as_i64()
        .ok_or_else(|| RepositoryError::internal("restore timestamp missing"))?;
      tx.execute(
        "INSERT INTO sessions(id,updated_at,record,folder,pinned,parent_id) VALUES(?,?,?,?,?,?)",
        params![id, updated, record.to_string(), folder, placement.pinned, placement.parent],
      )?;
    }
    if tx.execute("UPDATE archive_restore_ops SET state='restored',result=? WHERE id=? AND state='in_progress' AND nonce=?",params![result.to_string(),intent.request_id,intent.nonce])?!=1 {
      return Err(RepositoryError::internal("restore intent disappeared"));
    }
    tx.execute("INSERT INTO archive_consumptions(archive_id,request_id,sha256,bytes,cleanup) VALUES(?,?,?,?,'pending')",params![intent.archive_id,intent.request_id,digest,size as i64])?;
    tx.execute("DELETE FROM archives WHERE id=?", [&intent.archive_id])?;
    tx.commit()?;
    Ok(())
  }
  pub(crate) fn fail_restore(&self, id: &str, error: &Value) -> Result<(), RepositoryError> {
    self.lock()?.execute(
      "UPDATE archive_restore_ops SET state='failed',error=? WHERE id=? AND state='in_progress'",
      params![error.to_string(), id],
    )?;
    Ok(())
  }
  pub(crate) fn restore_intents(&self) -> Result<Vec<RestoreIntent>, RepositoryError> {
    let db = self.lock()?;
    let mut query = db.prepare(
      "SELECT id,archive_id,targets,nonce FROM archive_restore_ops WHERE state='in_progress'",
    )?;
    query
      .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?)))?
      .map(|row| {
        let (request_id, archive_id, targets, nonce) = row?;
        let targets = serde_json::from_str(&targets).map_err(RepositoryError::internal)?;
        Ok(RestoreIntent { request_id, archive_id, targets, nonce })
      })
      .collect()
  }
  pub(crate) fn restore_cleanups(&self) -> Result<Vec<Consumption>, RepositoryError> {
    let db = self.lock()?;
    let mut query = db.prepare(
      "SELECT archive_id,request_id,sha256,bytes FROM archive_consumptions WHERE cleanup='pending'",
    )?;
    Ok(
      query
        .query_map([], |r| {
          Ok(Consumption {
            archive_id: r.get(0)?,
            request_id: r.get(1)?,
            sha256: r.get(2)?,
            bytes: r.get::<_, i64>(3)? as u64,
          })
        })?
        .collect::<Result<_, _>>()?,
    )
  }
  pub(crate) fn finish_restore_cleanup(&self, item: &Consumption) -> Result<(), RepositoryError> {
    self.lock()?.execute(
      "UPDATE archive_consumptions SET cleanup='complete' WHERE archive_id=? AND request_id=?",
      params![item.archive_id, item.request_id],
    )?;
    Ok(())
  }
  pub(crate) fn protect_archive_delete(&self, id: &str) -> Result<(), RepositoryError> {
    let db = self.lock()?;
    if is_consumed(&db, id)? {
      return Err(RepositoryError::Missing);
    }
    if is_active(&db, id)? {
      return Err(active());
    }
    Ok(())
  }
}
fn verify_source(
  db: &Connection,
  id: &str,
  digest: &str,
  size: u64,
) -> Result<(), RepositoryError> {
  let source = archive_source(db, id)?;
  if source["sha256"] != digest || source["archive_bytes"] != size {
    return Err(stale());
  }
  Ok(())
}
