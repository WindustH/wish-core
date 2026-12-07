//! Shared authentication for extensions with the same wire contract.
use crate::protocol::{
  attempt::Call,
  endpoint::{AuthScheme, Credentials, Draft, Endpoint, volcengine},
  error::Error,
};
use crate::utils::time::unix_seconds;

pub(crate) fn bearer_ready(credentials: &Credentials) -> bool {
  !credentials.api_key.is_empty()
}

pub(crate) fn bearer_call(
  base: &str,
  path: &str,
  credentials: &Credentials,
  draft: Draft,
) -> Result<Call, Error> {
  let endpoint = Endpoint::new(base, path, AuthScheme::Bearer(None))?;
  endpoint.build_call(draft, credentials, unix_seconds())
}

/// Jimeng and Xiaoyunque share Volcengine Visual's `cn-north-1` / `cv` signing scope.
pub(crate) fn volcengine_visual_call(
  base: &str,
  path: &str,
  credentials: &Credentials,
  draft: Draft,
) -> Result<Call, Error> {
  let endpoint = Endpoint::new(base, path, AuthScheme::None)?;
  let now = unix_seconds();
  let mut call = endpoint.build_call(draft, credentials, now)?;
  volcengine::sign(&mut call, credentials, "cn-north-1", "cv", now)?;
  Ok(call)
}
