//! HTTP adapters; domain operations live in the application layer.
use crate::application::app::App;
use crate::application::settings;
use crate::application::settings::SaveConfig;
use crate::server::error::ApiError;
use axum::{
  Json,
  extract::{State, rejection::JsonRejection},
  response::{IntoResponse, Response},
};
use serde_json::Value;
use std::sync::Arc;

pub async fn get(State(app): State<Arc<App>>) -> Result<Json<Value>, ApiError> {
  Ok(Json(settings::get(app).await?))
}
pub async fn save(
  State(app): State<Arc<App>>,
  input: Result<Json<SaveConfig>, JsonRejection>,
) -> Response {
  let Json(input) = match input {
    Ok(input) => input,
    Err(rejection) => return ApiError::config_document().respond(rejection.status()),
  };
  settings::save(app, input).await.map(Json).into_response()
}
pub async fn defaults(State(app): State<Arc<App>>) -> Json<Value> {
  Json(settings::defaults(app).await)
}
pub async fn shells() -> Result<Json<Value>, ApiError> {
  Ok(Json(settings::shells().await?))
}
pub async fn proxy_environment() -> Json<Value> {
  Json(settings::proxy_environment().await)
}
