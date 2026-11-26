//! Removes the FTS5 history full-text search tables, triggers, and redundant `text` column.
use super::Data;

pub const SUMMARY: &str = "drop full-text history search tables and redundant indexed text";

pub fn apply(data: &mut Data<'_>) -> Result<(), String> {
  let Some(wish) = data.wish.as_deref() else {
    return Ok(());
  };
  wish
    .execute_batch(
      "DROP TRIGGER IF EXISTS wish_history_insert;
       DROP TRIGGER IF EXISTS wish_history_delete;
       DROP TABLE IF EXISTS wish_history_words;
       DROP TABLE IF EXISTS wish_history_substrings;",
    )
    .map_err(|error| format!("drop history search tables: {error}"))?;
  let has_text_column = wish
    .prepare("PRAGMA table_info(wish_history_index)")
    .and_then(|mut stmt| {
      let mut rows = stmt.query([])?;
      while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)?.eq_ignore_ascii_case("text") {
          return Ok(true);
        }
      }
      Ok(false)
    })
    .map_err(|error| format!("inspect wish_history_index: {error}"))?;
  if has_text_column {
    wish
      .execute_batch("ALTER TABLE wish_history_index DROP COLUMN text;")
      .map_err(|error| format!("drop wish_history_index.text: {error}"))?;
  }
  Ok(())
}
