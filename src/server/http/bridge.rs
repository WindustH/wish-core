//! Extracts the session bridge credential from an HTTP request.
use super::api_contract::Surface;
use crate::{
  application::{app::App, session::Descriptor},
  server::error::ApiError,
};
use axum::{
  extract::FromRequestParts,
  http::{HeaderMap, header::AUTHORIZATION, request::Parts},
};
use std::sync::Arc;
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
  headers
    .get(AUTHORIZATION)
    .and_then(|value| value.to_str().ok())
    .and_then(|value| value.strip_prefix("Bearer "))
}

/// Shared endpoints check the authenticated caller before extracting the body. Only a verified
/// scoped session actor skips the operator's versioned path and contract requirement.
pub(super) struct ManagementActor(pub Option<Descriptor>);

impl FromRequestParts<Arc<App>> for ManagementActor {
  type Rejection = ApiError;
  async fn from_request_parts(parts: &mut Parts, app: &Arc<App>) -> Result<Self, Self::Rejection> {
    let actor = management_actor(app, &parts.headers).await?;
    if actor.is_none() {
      parts
        .extensions
        .get::<Surface>()
        .ok_or_else(|| ApiError::internal("missing API surface"))?
        .require(&parts.headers)?;
    }
    Ok(Self(actor))
  }
}

pub(super) async fn management_actor(
  app: &App,
  headers: &HeaderMap,
) -> Result<Option<Descriptor>, ApiError> {
  Ok(crate::application::bridge_access::management_actor(app, management_bearer(headers)?).await?)
}

/// Unlike a tokenless operator request, a malformed or duplicate Authorization header is never
/// allowed to fall through as the operator. Other bridge routes keep their existing authentication.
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
