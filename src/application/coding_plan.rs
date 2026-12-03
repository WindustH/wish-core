//! Account boundary for the fixed, regional Coding Plan web services.
use super::{
  accounts::{AccountConfig, AccountRuntime},
  error::ApplicationError,
};
use crate::{extensions::package::CodingRegion as Region, protocol::error::Error};
use std::collections::BTreeMap;

pub(super) fn validate_binding(
  region: Region,
  ids: &[&str],
  accounts: &BTreeMap<String, AccountConfig>,
) -> Result<(), ApplicationError> {
  if ids.is_empty()
    || ids.iter().any(|id| {
      accounts.get(*id).is_none_or(|a| {
        a.preset.as_deref() != Some(region.account())
          || !(a.api_key.as_deref().is_some_and(|k| !k.trim().is_empty())
            || a.api_key_env.as_deref().is_some_and(|name| !name.trim().is_empty()))
      })
    })
  {
    return Err(ApplicationError::invalid(
      "Coding Plan web service needs an explicitly bound API key account for its own region",
    ));
  }
  Ok(())
}
pub(super) fn ready(region: Region, a: &AccountRuntime) -> bool {
  a.enabled
    && *a.current.read().unwrap()
    && a.config.preset.as_deref() == Some(region.account())
    && !a.client.get_api_key().trim().is_empty()
}
pub(super) fn key(region: Region, a: Option<&AccountRuntime>) -> Result<&str, Error> {
  a.filter(|a| ready(region, a)).map(|a| a.client.get_api_key()).ok_or_else(|| {
    Error::Build("no available Coding Plan API key account for the selected region".into())
  })
}
