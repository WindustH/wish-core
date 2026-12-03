//! Old entries have no delivery mode and remain steering input. Refuse downgrade: older
//! readers must not ignore the new mode and deliver postponed input as a steer.
use super::Data;

pub const SUMMARY: &str = "support durable queued input delivery";
pub fn apply(_: &mut Data<'_>) -> Result<(), String> {
  Ok(())
}
