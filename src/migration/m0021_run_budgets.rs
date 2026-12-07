//! Do not let older executables open new run budget settings or a model-turn-limit outcome.
//! Old records already deserialize with a default budget; history does not need rewriting.
use super::Data;
pub const SUMMARY: &str = "support durable run budgets and turn-limit outcomes";
pub fn apply(_: &mut Data<'_>) -> Result<(), String> {
  Ok(())
}
