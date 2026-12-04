//! The session list's records: one per session, `{"session": descriptor, "status": status}`, as
//! `SessionSlot::persist_index` saves it. Only top-level sessions have folder placements.
use super::{
  ManagementStore,
  folders::{folder_size, require_folder},
};
use crate::{
  storage::chat_run_projection::ChatRunProjection, storage::repository_error::RepositoryError,
  utils::time::Timestamp,
};
use rusqlite::{Connection, OptionalExtension, Params, TransactionBehavior, named_params, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionScope {
  #[default]
  Root,
  All,
}

/// An exact parent takes precedence over scope. Keeping the predicates separate allows SQLite
/// to use the parent index for roots and direct children alike.
fn parent_filter(scope: SessionScope, parent: Option<&str>) -> &'static str {
  match (scope, parent) {
    (SessionScope::All, None) => ":parent IS NULL",
    _ => "parent_id IS :parent",
  }
}

pub struct RelationshipInfo {
  pub parent_id: Option<String>,
  pub parent_name: Option<String>,
  pub children: Value,
  pub depth: i64,
  pub missing_ancestor: bool,
}

pub struct SessionFilter {
  pub start: usize,
  pub limit: usize,
  pub query: String,
  pub phase: String,
  pub tag: String,
  pub order: String,
  /// The folder whose listing `conversations` gives; none for the root.
  pub folder: Option<String>,
  /// Matching sessions wherever they are, instead of a folder's listing.
  pub flat: bool,
  pub scope: SessionScope,
  /// Direct children of this session, independent of folder placement and scope.
  pub parent: Option<String>,
}
impl SessionFilter {
  fn direction(&self) -> Result<&'static str, RepositoryError> {
    if self.limit == 0 {
      return Err(RepositoryError::invalid("limit must be positive"));
    }
    match self.order.as_str() {
      "asc" => Ok("ASC"),
      "desc" => Ok("DESC"),
      _ => Err(RepositoryError::invalid("order must be asc or desc")),
    }
  }
  fn session_source(&self) -> String {
    let parents = parent_filter(self.scope, self.parent.as_deref());
    format!("FROM sessions WHERE {parents} AND {SESSION_FILTER}")
  }
  fn session_total(&self, db: &Connection, source: &str) -> rusqlite::Result<i64> {
    db.query_row(
      &format!("SELECT count(*) {source}"),
      named_params! {":parent": self.parent, ":query": self.query, ":phase": self.phase, ":tag": self.tag},
      |row| row.get(0),
    )
  }
}
/// Words in the name or id, a phase (or `running`) and a tag.
const SESSION_FILTER: &str = "(:query='' OR instr(lower(json_extract(record,'$.session.name')),lower(:query))>0 OR instr(lower(id),lower(:query))>0) AND (:phase='' OR json_extract(record,'$.status.phase')=:phase OR (:phase='running' AND json_extract(record,'$.status.running')=1)) AND (:tag='' OR EXISTS(SELECT 1 FROM json_each(json_extract(record,'$.status.metadata.tags')) WHERE value=:tag))";

fn session_exists(db: &Connection, id: &str) -> rusqlite::Result<bool> {
  db.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)", [id], |row| row.get(0))
}

/// Validate a new link inside the same transaction that writes it. UNION (not UNION ALL) also
/// terminates if a pre-existing, manually edited database already contains a cycle.
fn check_parent(db: &Connection, id: &str, parent: &str) -> Result<(), RepositoryError> {
  if parent == id {
    return Err(RepositoryError::invalid("session cannot be its own parent"));
  }
  if !session_exists(db, parent)? {
    return Err(RepositoryError::MissingNamed("unknown parent session".into()));
  }
  let cycle = db.query_row(
    "WITH RECURSIVE ancestors(id) AS (SELECT ?1 UNION SELECT s.parent_id
       FROM sessions s JOIN ancestors a ON s.id=a.id WHERE s.parent_id IS NOT NULL)
     SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?2)",
    [parent, id],
    |row| row.get::<_, bool>(0),
  )?;
  if cycle {
    return Err(RepositoryError::invalid("session parent would create a cycle"));
  }
  Ok(())
}

fn revision(descriptor: &Value) -> Result<i64, RepositoryError> {
  descriptor.get("revision").map_or(Ok(0), |revision| {
    revision
      .as_i64()
      .filter(|n| *n >= 0)
      .ok_or_else(|| RepositoryError::internal("invalid session revision"))
  })
}

fn records(db: &Connection, sql: &str, params: impl Params) -> Result<Vec<Value>, RepositoryError> {
  let mut statement = db.prepare(sql)?;
  statement
    .query_map(params, |row| row.get::<_, String>(0))?
    .map(|row| serde_json::from_str(&row?).map_err(RepositoryError::internal))
    .collect()
}

// StatusView keeps pending_questions as an array. A suspended child with a pending question
// still contributes only one to attention via the OR predicate.
const CHILD_COUNTS: &str = "count(child.id),
  count(*) FILTER (WHERE json_extract(child.record,'$.status.running')=1),
  count(*) FILTER (WHERE json_extract(child.record,'$.status.phase')='Suspended'
                    OR json_array_length(child.record,'$.status.pending_questions')>0)";

fn child_counts_row(row: &rusqlite::Row, start: usize) -> rusqlite::Result<Value> {
  Ok(json!({
    "total": row.get::<_, i64>(start)?,
    "running": row.get::<_, i64>(start + 1)?,
    "attention": row.get::<_, i64>(start + 2)?,
  }))
}

/// Aggregate only the returned page's direct children, as a batch along sessions_parent.
fn include_child_counts<'a>(
  db: &Connection,
  records: impl Iterator<Item = &'a mut Value>,
) -> Result<(), RepositoryError> {
  let records: Vec<_> = records.collect();
  if records.is_empty() {
    return Ok(());
  }
  let ids: Vec<_> = records.iter().filter_map(|record| record["session"]["id"].as_str()).collect();
  let ids = serde_json::to_string(&ids).map_err(RepositoryError::internal)?;
  let mut statement = db.prepare(&format!(
    "SELECT child.parent_id,{CHILD_COUNTS} FROM sessions child
     WHERE child.parent_id IN (SELECT value FROM json_each(?1)) GROUP BY child.parent_id"
  ))?;
  let mut counts = statement
    .query_map([ids], |row| Ok((row.get::<_, String>(0)?, child_counts_row(row, 1)?)))?
    .collect::<Result<HashMap<_, _>, _>>()?;
  for record in records {
    record["children"] = record["session"]["id"]
      .as_str()
      .and_then(|id| counts.remove(id))
      .unwrap_or_else(|| json!({"total":0,"running":0,"attention":0}));
  }
  Ok(())
}

impl ManagementStore {
  pub fn save(&self, record: &Value) -> Result<(), RepositoryError> {
    self.save_at_placement(record, None)
  }

  /// Publish a new record in its intended folder atomically, so a failed placement cannot leave
  /// an exposed session a concurrent writer can make a parent.
  pub fn save_in_folder(&self, record: &Value, folder: &str) -> Result<(), RepositoryError> {
    self.save_at_placement(record, Some(folder))
  }

  fn save_at_placement(&self, record: &Value, folder: Option<&str>) -> Result<(), RepositoryError> {
    let descriptor = &record["session"];
    let id =
      descriptor["id"].as_str().ok_or_else(|| RepositoryError::internal("missing session id"))?;
    let timestamp = descriptor["updated_at"]
      .as_i64()
      .ok_or_else(|| RepositoryError::internal("invalid session timestamp"))?;
    let revision = revision(descriptor)?;
    let parent = match &descriptor["parent_id"] {
      Value::Null => None,
      Value::String(parent) => Some(parent.as_str()),
      _ => return Err(RepositoryError::internal("invalid session parent id")),
    };
    if parent.is_some() && folder.is_some() {
      return Err(RepositoryError::invalid("a subagent cannot have a separate folder"));
    }
    let json = record.to_string();
    let mut db = self.lock()?;
    // The hot path (status/index updates) needs just one UPDATE. Parent changes and creation use
    // the transaction below; a stale writer must not overwrite a newer descriptor/reparenting.
    if folder.is_none() && db.execute(
      "UPDATE sessions SET updated_at=max(updated_at,?2),
         record=CASE WHEN coalesce(json_extract(record,'$.status.last_run.sequence'),-1)
                          > coalesce(json_extract(?3,'$.status.last_run.sequence'),-1)
                     THEN json_set(json_set(?3,'$.session.updated_at',max(updated_at,?2)),
                                   '$.status.last_run',json_extract(record,'$.status.last_run'),
                                   '$.status.unseen_completion',json_extract(record,'$.status.unseen_completion'))
                     WHEN json_extract(record,'$.status.last_run.sequence')=json_extract(?3,'$.status.last_run.sequence')
                          AND json_extract(record,'$.status.unseen_completion.token') IS NULL
                     THEN json_remove(json_set(?3,'$.session.updated_at',max(updated_at,?2)),'$.status.unseen_completion')
                     WHEN ?2 < updated_at THEN json_set(?3,'$.session.updated_at',updated_at) ELSE ?3 END
       WHERE id=?1 AND parent_id IS ?4 AND coalesce(json_extract(record,'$.session.revision'),0) <= ?5",
      params![id, timestamp, json, parent, revision],
    )? != 0 {
      return Ok(());
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current: Option<(Option<String>, i64)> = tx.query_row(
      "SELECT parent_id,coalesce(json_extract(record,'$.session.revision'),0) FROM sessions WHERE id=?1",
      [id],
      |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    if let Some((_, current_revision)) = &current {
      if revision < *current_revision {
        return Err(RepositoryError::Conflict("session descriptor changed; try again".into()));
      }
    } else if super::archives::releasing(&tx, id)? {
      return Err(RepositoryError::Conflict("session release is pending".into()));
    }
    if let Some(folder) = folder {
      require_folder(&tx, folder)?;
    }
    if let Some(parent) = parent
      && current.as_ref().and_then(|(previous, _)| previous.as_deref()) != Some(parent)
    {
      check_parent(&tx, id, parent)?;
    }
    tx.execute(
      "INSERT INTO sessions(id,updated_at,record,parent_id,folder) VALUES(?1,?2,?3,?4,?5)
       ON CONFLICT(id) DO UPDATE SET updated_at=max(sessions.updated_at,excluded.updated_at),
         record=CASE WHEN coalesce(json_extract(sessions.record,'$.status.last_run.sequence'),-1)
                          > coalesce(json_extract(excluded.record,'$.status.last_run.sequence'),-1)
                     THEN json_set(json_set(excluded.record,'$.session.updated_at',max(sessions.updated_at,excluded.updated_at)),
                                   '$.status.last_run',json_extract(sessions.record,'$.status.last_run'),
                                   '$.status.unseen_completion',json_extract(sessions.record,'$.status.unseen_completion'))
                     WHEN json_extract(sessions.record,'$.status.last_run.sequence')=json_extract(excluded.record,'$.status.last_run.sequence')
                          AND json_extract(sessions.record,'$.status.unseen_completion.token') IS NULL
                     THEN json_remove(json_set(excluded.record,'$.session.updated_at',max(sessions.updated_at,excluded.updated_at)),'$.status.unseen_completion')
                     WHEN excluded.updated_at < sessions.updated_at
                     THEN json_set(excluded.record,'$.session.updated_at',sessions.updated_at) ELSE excluded.record END,
         parent_id=excluded.parent_id,
         folder=CASE WHEN excluded.parent_id IS NULL THEN coalesce(excluded.folder,sessions.folder) END,
         pinned=CASE WHEN excluded.parent_id IS NULL THEN sessions.pinned ELSE 0 END",
      params![id, timestamp, json, parent, folder],
    )?;
    tx.commit()?;
    Ok(())
  }

  /// Repair an existing projection without updating placement, timestamps or the remaining status.
  /// Missing rows are never recreated, and a delayed write cannot overwrite a newer sequence.
  pub(crate) fn project_chat_run(
    &self,
    id: &str,
    projection: ChatRunProjection,
  ) -> Result<bool, RepositoryError> {
    Ok(
      self.lock()?.execute(
        "UPDATE sessions SET record=json_set(record,'$.status.last_run',json(?2),'$.status.unseen_completion',json(?3))
       WHERE id=?1 AND (coalesce(json_extract(record,'$.status.last_run.sequence'),-1) < ?4
         OR (json_extract(record,'$.status.last_run.sequence') = ?4 AND ?3 = 'null'
            AND json_extract(record,'$.status.unseen_completion.token') IS NOT NULL))",
        params![id, serde_json::to_string(&projection.run).map_err(RepositoryError::internal)?,
                serde_json::to_string(&projection.unseen).map_err(RepositoryError::internal)?,
                i64::try_from(projection.run.sequence).map_err(RepositoryError::internal)?],
      )? != 0,
    )
  }

  /// Set or clear the parent and return the committed descriptor (not the whole status record).
  pub fn set_parent(&self, id: &str, parent: Option<&str>) -> Result<Value, RepositoryError> {
    let mut db = self.lock()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (updated_at, record): (i64, String) = tx
      .query_row("SELECT updated_at,record FROM sessions WHERE id=?1", [id], |row| {
        Ok((row.get(0)?, row.get(1)?))
      })
      .optional()?
      .ok_or_else(RepositoryError::not_found)?;
    if let Some(parent) = parent {
      check_parent(&tx, id, parent)?;
    }
    let mut record: Value = serde_json::from_str(&record).map_err(RepositoryError::internal)?;
    let descriptor = record
      .get_mut("session")
      .filter(|session| session.is_object())
      .ok_or_else(|| RepositoryError::internal("missing session descriptor"))?;
    let updated_at = updated_at
      .checked_add(1)
      .ok_or_else(|| RepositoryError::internal("session timestamp exhausted"))?
      .max(i64::try_from(Timestamp::now().0).map_err(RepositoryError::internal)?);
    let revision = revision(descriptor)?
      .checked_add(1)
      .ok_or_else(|| RepositoryError::internal("session revision exhausted"))?;
    descriptor["parent_id"] = json!(parent);
    descriptor["updated_at"] = json!(updated_at);
    descriptor["revision"] = json!(revision);
    tx.execute(
      "UPDATE sessions SET parent_id=?2,updated_at=?3,record=?4,
       folder=CASE WHEN ?2 IS NULL THEN folder END,pinned=CASE WHEN ?2 IS NULL THEN pinned ELSE 0 END WHERE id=?1",
      params![id, parent, updated_at, record.to_string()],
    )?;
    tx.commit()?;
    Ok(record["session"].take())
  }

  /// Use one snapshot for both directions. UNION visits each index row at most once,
  /// even in a damaged cycle. A valid upward chain has exactly one terminal row:
  /// a root, or (in a damaged index) the last reachable session before a missing parent.
  pub fn relationship_info(&self, id: &str) -> Result<RelationshipInfo, RepositoryError> {
    let db = self.lock()?;
    let (parent_id, parent_name, children, depth, missing_ancestor) = db.prepare(&format!(
      "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT s.id
         FROM sessions s JOIN tree ON s.parent_id=tree.id),
       ancestors(id,parent_id) AS (SELECT id,parent_id FROM sessions WHERE id=?1 UNION
         SELECT s.id,s.parent_id FROM sessions s JOIN ancestors a ON s.id=a.parent_id)
       SELECT {CHILD_COUNTS}, (SELECT count(*)-1 FROM tree),
              parent.id,json_extract(parent.record,'$.session.name'),
              (SELECT count(*)-1 FROM ancestors),
              (SELECT a.parent_id IS NOT NULL FROM ancestors a LEFT JOIN sessions p ON p.id=a.parent_id
                 WHERE p.id IS NULL)
       FROM sessions owner
       LEFT JOIN sessions parent ON parent.id=owner.parent_id
       LEFT JOIN sessions child ON child.parent_id=owner.id
       WHERE owner.id=?1 GROUP BY owner.id"
    ))?
    .query_row([id], |row| {
      let mut children = child_counts_row(row, 0)?;
      children["descendants"] = json!(row.get::<_, i64>(3)?);
      Ok((row.get(4)?,row.get(5)?,children,row.get(6)?,row.get::<_, Option<bool>>(7)?))
    }).optional()?.ok_or_else(RepositoryError::not_found)?;
    Ok(RelationshipInfo {
      parent_id,
      parent_name,
      children,
      depth,
      missing_ancestor: missing_ancestor
        .ok_or_else(|| RepositoryError::internal("cycle in session ancestry"))?,
    })
  }

  /// All storage rows in the normal index order, resolving display parents in the same scan.
  pub fn storage_records(&self) -> Result<Vec<Value>, RepositoryError> {
    let db = self.lock()?;
    let mut query = db.prepare("SELECT s.record,p.id,json_extract(p.record,'$.session.name')
      FROM sessions s LEFT JOIN sessions p ON p.id=s.parent_id ORDER BY s.updated_at DESC,s.id DESC")?;
    let mut rows = query.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
      let mut record: Value =
        serde_json::from_str(&row.get::<_, String>(0)?).map_err(RepositoryError::internal)?;
      record["parent_id"] = json!(row.get::<_, Option<String>>(1)?);
      record["parent_name"] = json!(row.get::<_, Option<String>>(2)?);
      records.push(record);
    }
    Ok(records)
  }

  pub fn read(&self, id: &str) -> Result<Value, RepositoryError> {
    self.record(id)?.ok_or_else(RepositoryError::not_found)
  }
  fn record(&self, id: &str) -> Result<Option<Value>, RepositoryError> {
    let value: Option<String> = self
      .lock()?
      .query_row("SELECT record FROM sessions WHERE id=?1", [id], |r| r.get(0))
      .optional()?;
    value.map(|value| serde_json::from_str(&value).map_err(RepositoryError::internal)).transpose()
  }
  pub fn exists(&self, id: &str) -> Result<bool, RepositoryError> {
    Ok(session_exists(&*self.lock()?, id)?)
  }
  /// Two matches suffice to distinguish an exact, case-insensitive name from ambiguity.
  pub fn named_sessions(
    &self,
    name: &str,
    scope: SessionScope,
    parent: Option<&str>,
  ) -> Result<Vec<String>, RepositoryError> {
    let db = self.lock()?;
    let filter = parent_filter(scope, parent);
    let mut query = db.prepare(&format!(
      "SELECT id FROM sessions WHERE {filter} AND json_extract(record,'$.session.name')=:name COLLATE NOCASE LIMIT 2"
    ))?;
    query
      .query_map(named_params! {":name": name, ":parent": parent}, |row| row.get(0))?
      .collect::<Result<_, _>>()
      .map_err(Into::into)
  }
  /// Resolve unique candidate IDs with bounded SQL batches and one lock.
  pub fn existing_sessions(&self, ids: &[String]) -> Result<Vec<String>, RepositoryError> {
    if ids.is_empty() {
      return Ok(Vec::new());
    }
    let db = self.lock()?;
    let mut found = HashSet::<String>::new();
    for chunk in ids.chunks(200) {
      let sql =
        format!("SELECT id FROM sessions WHERE id IN ({})", vec!["?"; chunk.len()].join(","));
      let mut query = db.prepare(&sql)?;
      for id in query.query_map(rusqlite::params_from_iter(chunk), |row| row.get(0))? {
        found.insert(id?);
      }
    }
    Ok(ids.iter().filter(|id| found.contains(*id)).cloned().collect())
  }
  /// A bounded page and the full count of matching index records.
  pub fn list(&self, q: SessionFilter) -> Result<RecordPage<Value>, RepositoryError> {
    let direction = q.direction()?;
    let limit = i64::try_from(q.limit).map_err(RepositoryError::internal)?;
    let start = i64::try_from(q.start).map_err(RepositoryError::internal)?;
    let source = q.session_source();
    let mut db = self.lock()?;
    let tx = db.transaction()?;
    let total = q.session_total(&tx, &source)?;
    let mut items = records(
      &tx,
      &format!(
        "SELECT record {source} ORDER BY updated_at {direction},id {direction} LIMIT :limit OFFSET :start"
      ),
      named_params! {":parent": q.parent, ":query": q.query, ":phase": q.phase, ":tag": q.tag, ":limit": limit, ":start": start},
    )?;
    include_child_counts(&tx, items.iter_mut())?;
    tx.commit()?;
    RecordPage::new(items, total, &q)
  }

  pub fn delete(&self, id: &str) -> Result<(), RepositoryError> {
    let mut db = self.lock()?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    super::archives::require_leaf(&tx, id)?;
    tx.execute("DELETE FROM sessions WHERE id=?1", [id])?;
    tx.commit()?;
    Ok(())
  }

  /// Sessions in the requested scope, newest first.
  pub fn list_all(
    &self,
    scope: SessionScope,
    parent: Option<&str>,
  ) -> Result<Vec<Value>, RepositoryError> {
    let filter = parent_filter(scope, parent);
    records(
      &*self.lock()?,
      &format!("SELECT record FROM sessions WHERE {filter} ORDER BY updated_at DESC,id DESC"),
      named_params! {":parent": parent},
    )
  }
  pub fn count(&self, scope: SessionScope) -> Result<i64, RepositoryError> {
    let sql = match scope {
      SessionScope::All => "SELECT count(*) FROM sessions",
      SessionScope::Root => "SELECT count(*) FROM sessions WHERE parent_id IS NULL",
    };
    Ok(self.lock()?.query_row(sql, [], |row| row.get(0))?)
  }

  /// Browsing a folder gives its folders by name, then its sessions by time, pinned first in
  /// each. Searching, flat mode and a parent filter give sessions across folders. Counts and
  /// page selection both apply the parent scope before paging or hydrating any session records.
  pub fn conversations(
    &self,
    q: SessionFilter,
  ) -> Result<RecordPage<ConversationRow>, RepositoryError> {
    let direction = q.direction()?;
    let limit = i64::try_from(q.limit).map_err(RepositoryError::internal)?;
    let start = i64::try_from(q.start).map_err(RepositoryError::internal)?;
    let searching = q.flat
      || q.parent.is_some()
      || !(q.query.is_empty() && q.phase.is_empty() && q.tag.is_empty());
    let mut db = self.lock()?;
    let tx = db.transaction()?;
    let (rows, total) = {
      let read = |row: &rusqlite::Row| -> rusqlite::Result<(bool, String, Option<String>, bool)> {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
      };
      if searching {
        let source = q.session_source();
        let total = q.session_total(&tx, &source)?;
        let mut statement = tx.prepare(&format!(
          "SELECT 0,id,folder,pinned {source} ORDER BY updated_at {direction},id {direction} LIMIT :limit OFFSET :start"
        ))?;
        let rows = statement.query_map(
            named_params!{":parent": q.parent, ":query": q.query, ":phase": q.phase, ":tag": q.tag, ":limit": limit, ":start": start},
            read,
          )?.collect::<Result<Vec<_>, _>>()?;
        (rows, total)
      } else {
        // A directory is never a flat/all-sessions view. Children belong to the parent session.
        let parents = "parent_id IS NULL";
        let total: i64 = tx.query_row(
          &format!(
            "SELECT (SELECT count(*) FROM folders WHERE parent IS :folder) + \
                    (SELECT count(*) FROM sessions WHERE folder IS :folder AND {parents})"
          ),
          named_params! {":folder": q.folder},
          |row| row.get(0),
        )?;
        let mut statement = tx.prepare(&format!(
          "SELECT is_folder,id,parent,pinned FROM (\
           SELECT 1 AS is_folder,id,parent,pinned,name,0 AS updated_at FROM folders WHERE parent IS :folder \
           UNION ALL SELECT 0,id,folder,pinned,'',updated_at FROM sessions WHERE folder IS :folder AND {parents}) \
           ORDER BY is_folder DESC,pinned DESC,name COLLATE NOCASE,updated_at {direction},id LIMIT :limit OFFSET :start"
        ))?;
        let rows = statement
          .query_map(named_params! {":folder": q.folder, ":limit": limit, ":start": start}, read)?
          .collect::<Result<Vec<_>, _>>()?;
        (rows, total)
      }
    };
    // Selection and record hydration share one committed view.
    let mut items = Vec::new();
    let mut folders =
      tx.prepare("SELECT id,name,parent,pinned,created_at FROM folders WHERE id=?1")?;
    let mut sessions = tx.prepare("SELECT record FROM sessions WHERE id=?1")?;
    for (is_folder, id, parent, pinned) in rows {
      let entry = if is_folder {
        let record = folders.query_row([&id], super::folders::folder_row)?;
        let size = folder_size(&tx, &id)?;
        ConversationEntry::Folder { record, size }
      } else {
        let record: String = sessions.query_row([&id], |row| row.get(0))?;
        ConversationEntry::Session(
          serde_json::from_str(&record).map_err(RepositoryError::internal)?,
        )
      };
      items.push(ConversationRow { entry, parent, pinned });
    }
    drop((folders, sessions));
    include_child_counts(
      &tx,
      items.iter_mut().filter_map(|row| match &mut row.entry {
        ConversationEntry::Session(record) => Some(record),
        _ => None,
      }),
    )?;
    tx.commit()?;
    RecordPage::new(items, total, &q)
  }
}

/// Query results, with no HTTP serialization contract.
pub struct RecordPage<T> {
  pub items: Vec<T>,
  pub next: Option<usize>,
  pub total: usize,
}
impl<T> RecordPage<T> {
  fn new(items: Vec<T>, total: i64, filter: &SessionFilter) -> Result<Self, RepositoryError> {
    let total = usize::try_from(total).map_err(RepositoryError::internal)?;
    let end = filter.start.saturating_add(items.len());
    Ok(Self { items, next: (end < total).then_some(end), total })
  }
}
pub struct ConversationRow {
  pub entry: ConversationEntry,
  pub parent: Option<String>,
  pub pinned: bool,
}
pub enum ConversationEntry {
  Folder { record: super::FolderRecord, size: u64 },
  Session(Value),
}
