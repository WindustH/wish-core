//! The operator transport is versioned independently of the executable and on-disk format.
//! Pair by request header, never by URL.
use super::{App, Request, Response, State, media_grant};
use crate::server::error::ApiError;
use axum::{http::HeaderMap, middleware::Next, response::IntoResponse};
use serde_json::json;
use std::sync::Arc;

pub(super) const VERSION: u32 = 4;
const HEADER: &str = "x-wish-api-contract";

pub(super) fn require(headers: &HeaderMap) -> Result<(), ApiError> {
  let mut values = headers.get_all(HEADER).iter();
  if values.next().and_then(|v| v.to_str().ok()) == Some("4") && values.next().is_none() {
    Ok(())
  } else {
    Err(
      ApiError::conflict("This client is not paired with the server API. Use a matching client.")
        .with_code("client.api_contract_mismatch")
        .with_details(json!({"expected": VERSION})),
    )
  }
}

fn authenticate(app: &App, headers: &HeaderMap) -> Result<(), ApiError> {
  if let Some(token) = &app.bearer_token
    && !super::bridge::bearer_token(headers).is_some_and(|s| crate::utils::token::matches(token, s))
  {
    return Err(ApiError::unauthorized());
  }
  Ok(())
}

// A client need not know the contract it is asking to discover.
pub(super) async fn discovery(
  State(app): State<Arc<App>>,
  request: Request,
  next: Next,
) -> Response {
  if let Err(error) = authenticate(&app, request.headers()) {
    return error.into_response();
  }
  next.run(request).await
}

pub(super) async fn gate(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
  if !media_grant::authorized(&request, app.download_grant_key())
    && let Err(error) =
      authenticate(&app, request.headers()).and_then(|()| require(request.headers()))
  {
    return error.into_response();
  }
  next.run(request).await
}

/// Pair explicit operator clients even if routing finds no such endpoint on this server.
/// Non-operator callers still get the usual 404 for an unknown API path.
pub(super) async fn unmatched(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiError {
  if headers.contains_key(HEADER)
    && let Err(error) = authenticate(&app, &headers).and_then(|()| require(&headers))
  {
    return error;
  }
  ApiError::not_found()
}
