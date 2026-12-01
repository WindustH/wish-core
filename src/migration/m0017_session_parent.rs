//! The management index keeps a session's current parent apart from its creator and folder.
use super::Data;

pub const SUMMARY: &str = "index session parents without changing their creators or folders";

pub fn apply(data: &mut Data<'_>) -> Result<(), String> {
  let Some(db) = data.management else { return Ok(()) };
  let failed = |error: rusqlite::Error| error.to_string();
  let (columns, has_parent): (i64, bool) = db
    .query_row(
      "SELECT count(*), count(*) FILTER (WHERE name='parent_id') > 0 FROM pragma_table_info('sessions')",
      [],
      |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .map_err(failed)?;
  if columns == 0 {
    // The catalog schema will be created on open.
    return Ok(());
  }
  if !has_parent {
    db.execute_batch("ALTER TABLE sessions ADD COLUMN parent_id TEXT;").map_err(failed)?;
  }
  // Older descriptors have no parent. Preserve explicit links already present in descriptors,
  // letting an already populated column win if it disagrees during recovery.
  db.execute_batch(
    "UPDATE sessions SET parent_id=json_extract(record,'$.session.parent_id')
     WHERE parent_id IS NULL AND json_type(record,'$.session.parent_id')='text';
     UPDATE sessions SET record=json_set(record,'$.session.parent_id',parent_id)
     WHERE parent_id IS NOT NULL AND json_extract(record,'$.session.parent_id') IS NOT parent_id;
     CREATE INDEX IF NOT EXISTS sessions_parent ON sessions(parent_id,updated_at DESC,id);",
  )
  .map_err(failed)
}
