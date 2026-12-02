//! Application identity and environment-backed configuration secrets.
pub const WISH_USER_AGENT: &str = concat!("wish/", env!("CARGO_PKG_VERSION"));
/// A secret the configuration names by environment variable.
pub fn read_secret(name: &str) -> Result<String, super::error::ApplicationError> {
  use super::error::ApplicationError;
  let value = std::env::var(name).map_err(|_| {
    ApplicationError::invalid("Configured environment variable is unavailable")
      .with_code("config.env_missing")
  })?;
  if value.is_empty() {
    return Err(
      ApplicationError::invalid("Configured environment variable is empty")
        .with_code("config.env_empty"),
    );
  }
  Ok(value)
}
