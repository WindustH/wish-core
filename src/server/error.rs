//! Converts application failures to HTTP responses at the server boundary.
pub use crate::application::error::ApplicationError as ApiError;
use axum::{
  Json,
  http::StatusCode,
  response::{IntoResponse, Response},
};
impl IntoResponse for ApiError {
  fn into_response(self) -> Response {
    let status = StatusCode::from_u16(self.kind.http_status()).expect("valid application status");
    self.respond(status)
  }
}
impl ApiError {
  pub(super) fn respond(self, status: StatusCode) -> Response {
    (
      status,
      Json(serde_json::json!({"error":{
        "code":self.code(), "message":self.public_message(), "details":self.details
      }})),
    )
      .into_response()
  }
}
