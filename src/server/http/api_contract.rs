//! The operator transport is versioned independently of the executable and on-disk format.
//! Keep the old paths recognizable so old authenticated UIs receive a typed refusal.
use super::{App, Request, Response, State, media_grant};
use crate::server::error::ApiError;
use axum::{http::HeaderMap, middleware::Next, response::IntoResponse};
use serde_json::json;
use std::sync::Arc;

pub(super) const VERSION: u32 = 1;
const HEADER: &str = "x-wish-api-contract";

#[derive(Clone, Copy)]
pub(super) enum Surface {
  Legacy,
  V1,
}

impl Surface {
  pub(super) fn require(self, headers: &HeaderMap) -> Result<(), ApiError> {
    let mut values = headers.get_all(HEADER).iter();
    if matches!(self, Self::V1)
      && values.next().is_some_and(|value| value.as_bytes() == b"1")
      && values.next().is_none()
    {
      Ok(())
    } else {
      Err(
        ApiError::conflict("This client is not paired with the server API. Use a matching client.")
          .with_code("client.api_contract_mismatch")
          .with_details(json!({"expected": VERSION})),
      )
    }
  }
}

pub(super) async fn gate(
  State((app, surface)): State<(Arc<App>, Surface)>,
  request: Request,
  next: Next,
) -> Response {
  // Only a valid, scoped GET/HEAD grant bypasses the operator guard. Neither unsigned
  // downloads nor the requests that mint grants can use this branch.
  if !media_grant::authorized(&request, app.download_grant_key()) {
    if let Some(token) = &app.bearer_token
      && !super::bridge::bearer_token(request.headers())
        .is_some_and(|supplied| crate::utils::token::matches(token, supplied))
    {
      return ApiError::unauthorized().into_response();
    }
    if let Err(error) = surface.require(request.headers()) {
      return error.into_response();
    }
  }
  next.run(request).await
}
