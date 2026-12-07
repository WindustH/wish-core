//! UTC calendar conversions for daily usage reports.
use super::repository_error::RepositoryError;
use chrono::{DateTime, NaiveDate};

/// Unix milliseconds at midnight UTC for a calendar date written as `YYYY-MM-DD`.
pub fn parse_day_start(date: &str) -> Option<i64> {
  if date.len() != 10
    || !date.bytes().enumerate().all(|(i, b)| match i {
      4 | 7 => b == b'-',
      _ => b.is_ascii_digit(),
    })
  {
    return None;
  }
  let date = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
  Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis())
}

/// The UTC date at Unix milliseconds.
pub fn format_date(ms: i64) -> Result<String, RepositoryError> {
  DateTime::from_timestamp_millis(ms)
    .map(|date| date.date_naive().to_string())
    .ok_or_else(|| RepositoryError::internal("UTC date out of range"))
}
