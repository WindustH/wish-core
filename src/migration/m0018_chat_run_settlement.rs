use super::Data;

pub const SUMMARY: &str = "allow durable chat run settlements (without backfilling history)";

// Old headers have no settlement. Do not guess from legacy Finished events. The storage worker
// creates its optional, derived projection table upon opening; existing rows need no rewrite.
pub fn apply(_data: &mut Data<'_>) -> Result<(), String> {
  Ok(())
}
