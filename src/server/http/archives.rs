use crate::{
  application::{
    app::App,
    archives::{self, Include},
  },
  server::error::ApiError,
  storage::management::archives::Filter,
};
use axum::{
  Json,
  extract::{Path, Query, State},
  http::{HeaderMap, StatusCode},
  response::Response,
};
use serde_json::{Value, json};
use std::sync::Arc;

pub(super) fn optional_body<T: serde::de::DeserializeOwned + Default>(
  body: &[u8],
) -> Result<T, ApiError> {
  if body.is_empty() {
    return Ok(T::default());
  }
  serde_json::from_slice(body).map_err(|e| ApiError::invalid(e.to_string()))
}
pub async fn archive(
  State(app): State<Arc<App>>,
  super::bridge::ManagementActor(actor): super::bridge::ManagementActor,
  Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
  archive_as(&app, id, actor).await
}
pub(super) async fn archive_as(
  app: &Arc<App>,
  id: String,
  actor: Option<crate::application::session::Descriptor>,
) -> Result<Json<Value>, ApiError> {
  Ok(Json(archives::package_as(app, id, false, Include::default(), actor).await?))
}
pub async fn export(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  input: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
  let m = archives::package(&app, id.clone(), true, optional_body(&input)?).await?;
  let key = m["archive_id"].as_str().ok_or_else(|| ApiError::internal("missing export ID"))?;
  let expires =
    m["expires_at"].as_u64().ok_or_else(|| ApiError::internal("missing export expiry"))?;
  let url = super::media_grant::package_url(&app, &format!("/exports/{key}"), expires / 1000);
  Ok(Json(
    json!({"export_id":key,"session_id":id,"filename":archives::filename(&m)?,"bytes":m["archive_bytes"],"expires_at":expires,"download_url":url}),
  ))
}
pub async fn list(
  State(app): State<Arc<App>>,
  Query(query): Query<Filter>,
) -> Result<Json<Value>, ApiError> {
  Ok(Json(archives::list(&app, query).await?))
}
pub async fn detail(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
  Ok(Json(archives::detail(&app, &id, false).await?))
}
pub async fn remove(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
  archives::remove(&app, id, false).await?;
  Ok(StatusCode::NO_CONTENT)
}
async fn file(
  app: Arc<App>,
  id: String,
  headers: HeaderMap,
  export: bool,
) -> Result<Response, ApiError> {
  let (opened, filename) = archives::download(&app, &id, export).await?;
  let mut response = super::content::serve_file(opened, headers).await?;
  response.headers_mut().insert(
    axum::http::header::CONTENT_DISPOSITION,
    format!("attachment; filename=\"{filename}\"").parse().map_err(ApiError::internal)?,
  );
  Ok(response)
}
pub async fn download(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  headers: HeaderMap,
) -> Result<Response, ApiError> {
  file(app, id, headers, false).await
}
pub async fn download_export(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  headers: HeaderMap,
) -> Result<Response, ApiError> {
  file(app, id, headers, true).await
}

pub async fn download_grant(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
  archives::detail(&app, &id, false).await?;
  let expires = crate::utils::time::unix_seconds() + 900;
  Ok(Json(
    json!({"download_url":super::media_grant::package_url(&app, &format!("/archives/{id}/download"), expires)}),
  ))
}

fn require_restore_operator(app: &App, headers: &HeaderMap) -> Result<(), ApiError> {
  match (app.bearer_token.as_deref(), super::bridge::management_bearer(headers)?) {
    (None, None) => Ok(()),
    (Some(expected), Some(provided)) if crate::utils::token::matches(expected, provided) => Ok(()),
    _ => Err(ApiError::unauthorized()),
  }
}
fn restore_response(status: StatusCode, body: Value) -> Response {
  use axum::{http::header::CACHE_CONTROL, response::IntoResponse};
  (status, [(CACHE_CONTROL, "no-store")], Json(body)).into_response()
}
pub async fn restore_preview(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  headers: HeaderMap,
) -> Result<Response, ApiError> {
  require_restore_operator(&app, &headers)?;
  Ok(restore_response(StatusCode::OK, archives::restore::preview(&app, id).await?))
}
pub async fn restore(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  headers: HeaderMap,
  body: Result<Json<archives::restore::Request>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, ApiError> {
  require_restore_operator(&app, &headers)?;
  let Json(body) = body.map_err(|error| {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
      ApiError::invalid("Archive restoration request is too large")
        .with_kind(crate::application::error::ErrorKind::TooLarge)
    } else {
      ApiError::invalid("Expected an archive restoration request with a UUID and preview token")
    }
  })?;
  let result = archives::restore::submit(&app, id, body).await?;
  let status = if result["state"] == "in_progress" { StatusCode::ACCEPTED } else { StatusCode::OK };
  Ok(restore_response(status, result))
}
pub async fn restore_status(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  headers: HeaderMap,
) -> Result<Response, ApiError> {
  require_restore_operator(&app, &headers)?;
  Ok(restore_response(StatusCode::OK, archives::restore::status(&app, id).await?))
}
