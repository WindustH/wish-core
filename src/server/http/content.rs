//! Attachment and user-input HTTP adapters.
use crate::application::{
  app::App,
  attachments::{self, Blob, BlobMetadata},
  input::Input,
  session_commands,
};
use crate::server::error::ApiError;
use axum::{
  Json,
  body::Body,
  extract::{Path, Query, State},
  http::{HeaderMap, StatusCode, header},
};
use serde_json::Value;
use std::sync::Arc;
#[derive(serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LibraryQuery {
  start: u64,
  limit: usize,
  include_hidden: bool,
  folder: Option<String>,
}
impl Default for LibraryQuery {
  fn default() -> Self {
    Self { start: 0, limit: 50, include_hidden: false, folder: None }
  }
}
#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadQuery {
  #[serde(default)]
  temporary: bool,
  name: Option<String>,
}
pub async fn list(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  Query(query): Query<LibraryQuery>,
) -> Result<Json<crate::storage::blobs::catalog::Page>, ApiError> {
  let start = usize::try_from(query.start)
    .map_err(|_| crate::application::error::ApplicationError::invalid("start is too large"))?;
  Ok(Json(
    attachments::list_in(&app, &id, start, query.limit, query.include_hidden, query.folder).await?,
  ))
}
pub async fn create_folder(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  Json(input): Json<crate::storage::blobs::library::FolderInput>,
) -> Result<Json<crate::storage::blobs::library::Folder>, ApiError> {
  Ok(Json(attachments::create_folder(&app, &id, input).await?))
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderName {
  name: String,
}
pub async fn rename_folder(
  State(app): State<Arc<App>>,
  Path((id, folder)): Path<(String, String)>,
  Json(input): Json<FolderName>,
) -> Result<Json<crate::storage::blobs::library::Folder>, ApiError> {
  Ok(Json(attachments::rename_folder(&app, &id, folder, input.name).await?))
}
pub async fn delete_folder(
  State(app): State<Arc<App>>,
  Path((id, folder)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
  attachments::delete_folder(&app, &id, folder).await?;
  Ok(Json(serde_json::json!({"deleted":true})))
}
pub async fn move_library_items(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  Json(input): Json<crate::storage::blobs::library::FolderMove>,
) -> Result<Json<Value>, ApiError> {
  attachments::move_library_items(&app, &id, input).await?;
  Ok(Json(serde_json::json!({"moved":true})))
}
pub async fn batch_library(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  Json(input): Json<attachments::LibraryBatchRequest>,
) -> Result<Json<Value>, ApiError> {
  Ok(Json(attachments::batch_library(&app, &id, input).await?))
}
pub async fn update_library(
  State(app): State<Arc<App>>,
  Path((id, blob)): Path<(String, String)>,
  Json(patch): Json<crate::storage::blobs::library::Patch>,
) -> Result<Json<crate::storage::blobs::library::Entry>, ApiError> {
  Ok(Json(attachments::update_library(&app, &id, &blob, patch).await?))
}
pub async fn cleanup_library(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  Json(input): Json<crate::application::library_cleanup::CleanupRequest>,
) -> Result<Json<crate::application::library_cleanup::CleanupResult>, ApiError> {
  Ok(Json(crate::application::library_cleanup::cleanup(&app, &id, input).await?))
}
pub async fn delete(
  State(app): State<Arc<App>>,
  Path((id, blob)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
  attachments::delete(&app, &id, &blob).await?;
  Ok(Json(serde_json::json!({"deleted":true})))
}
pub async fn upload(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  Query(query): Query<UploadQuery>,
  body: Body,
) -> Result<Json<Blob>, ApiError> {
  Ok(Json(
    attachments::upload_stream(&app, &id, body.into_data_stream(), query.temporary, query.name)
      .await?,
  ))
}
pub async fn download(
  State(app): State<Arc<App>>,
  Path((id, blob)): Path<(String, String)>,
  request: HeaderMap,
) -> Result<axum::response::Response, ApiError> {
  serve_file(attachments::open(&app, &id, &blob).await?, request).await
}
pub(super) async fn serve_file(
  mut opened: attachments::BlobReader,
  request: HeaderMap,
) -> Result<axum::response::Response, ApiError> {
  use axum::{body::Body, response::IntoResponse};
  use tokio::io::{AsyncReadExt, AsyncSeekExt};
  let length = opened.length;
  let etag = &opened.version;
  let mut headers = HeaderMap::new();
  headers.insert(
    header::CONTENT_TYPE,
    opened
      .mime_type
      .parse()
      .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream")),
  );
  headers.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
  headers.insert(header::ETAG, etag.parse().map_err(ApiError::internal)?);
  // Browser-private storage with validation on reuse: mutable local links and
  // revoked access must never be served from a fresh shared/public cache.
  headers.insert(header::CACHE_CONTROL, "private, no-cache".parse().unwrap());
  headers.insert(header::VARY, "Authorization".parse().unwrap());
  if super::conditional::not_modified(&request, etag) {
    return Ok((StatusCode::NOT_MODIFIED, headers, Body::empty()).into_response());
  }
  headers
    .insert(header::HeaderName::from_static("x-content-type-options"), "nosniff".parse().unwrap());
  let range = request
    .get(header::RANGE)
    .filter(|_| request.get(header::IF_RANGE).is_none_or(|v| v == etag.as_str()));
  let (start, end, status) = if let Some(value) = range {
    let parsed = value.to_str().ok().and_then(|s| byte_range(s, length));
    let Some((start, end)) = parsed else {
      headers.insert(header::CONTENT_RANGE, format!("bytes */{length}").parse().unwrap());
      return Ok((StatusCode::RANGE_NOT_SATISFIABLE, headers, Body::empty()).into_response());
    };
    headers.insert(header::CONTENT_RANGE, format!("bytes {start}-{end}/{length}").parse().unwrap());
    (start, end + 1, StatusCode::PARTIAL_CONTENT)
  } else {
    (0, length, StatusCode::OK)
  };
  headers.insert(header::CONTENT_LENGTH, (end - start).to_string().parse().unwrap());
  opened
    .file
    .seek(std::io::SeekFrom::Start(start))
    .await
    .map_err(crate::application::error::ApplicationError::internal)?;
  let stream = futures_util::stream::try_unfold(
    (opened.file, end - start),
    |(mut file, remaining)| async move {
      if remaining == 0 {
        return Ok::<_, std::io::Error>(None);
      }
      let mut chunk = vec![0u8; remaining.min(64 * 1024) as usize];
      let read = file.read(&mut chunk).await?;
      if read == 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "blob truncated"));
      }
      chunk.truncate(read);
      Ok(Some((chunk, (file, remaining - read as u64))))
    },
  );
  Ok((status, headers, Body::from_stream(stream)).into_response())
}
pub(super) fn byte_range(value: &str, length: u64) -> Option<(u64, u64)> {
  if length == 0 {
    return None;
  }
  let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
  if start.is_empty() {
    let suffix: u64 = end.parse().ok()?;
    return (suffix > 0).then(|| (length.saturating_sub(suffix), length - 1));
  }
  let start: u64 = start.parse().ok()?;
  let end = if end.is_empty() { length - 1 } else { end.parse::<u64>().ok()?.min(length - 1) };
  (start < length && start <= end).then_some((start, end))
}
pub async fn metadata(
  State(app): State<Arc<App>>,
  Path((id, blob)): Path<(String, String)>,
) -> Result<Json<BlobMetadata>, ApiError> {
  Ok(Json(attachments::metadata(&app, &id, &blob).await?))
}
pub async fn input(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  Json(input): Json<Input>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
  Ok((StatusCode::ACCEPTED, Json(session_commands::submit_input(app, id, input).await?)))
}

pub async fn upload_draft(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  body: Body,
) -> Result<Json<Blob>, ApiError> {
  Ok(Json(attachments::upload_draft_stream(&app, &id, body.into_data_stream()).await?))
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalFile {
  path: String,
  #[serde(default)]
  temporary: bool,
}
pub async fn link(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  Json(input): Json<LocalFile>,
) -> Result<Json<Blob>, ApiError> {
  Ok(Json(attachments::link(&app, &id, &input.path, input.temporary).await?))
}
