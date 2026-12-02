//! Extracts the session bridge credential from an HTTP request.
use axum::http::{HeaderMap, header::AUTHORIZATION};
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
  headers
    .get(AUTHORIZATION)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.strip_prefix("Bearer "))
}

/// Unlike a tokenless operator request, a malformed or duplicate Authorization header is never
/// allowed to fall through as the operator. Other bridge routes keep their existing authentication.
pub async fn management_actor(
  app: &crate::application::app::App,
  headers: &HeaderMap,
) -> Result<Option<crate::application::session::Descriptor>, crate::server::error::ApiError> {
  crate::application::bridge_access::management_actor(app, management_bearer(headers)?).await
}

pub(super) fn management_bearer(
  headers: &HeaderMap,
) -> Result<Option<&str>, crate::server::error::ApiError> {
  let bearer = if headers.contains_key(AUTHORIZATION) {
    if headers.get_all(AUTHORIZATION).iter().count() != 1 {
      return Err(crate::server::error::ApiError::unauthorized());
    }
    Some(bearer_token(headers).ok_or_else(crate::server::error::ApiError::unauthorized)?)
  } else {
    None
  };
  Ok(bearer)
}
