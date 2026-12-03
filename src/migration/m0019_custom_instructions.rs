//! Compatible reads of older headers; mark new headers before older writers can open them.
use super::Data;

pub const SUMMARY: &str = "support authoritative per-session custom instructions";
pub fn apply(_: &mut Data<'_>) -> Result<(), String> {
  // No legacy System or user-writable metadata is promoted by migration.
  Ok(())
}
