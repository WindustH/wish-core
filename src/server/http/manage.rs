//! HTTP adapters; domain operations live in the application layer.
use crate::application::session_commands;
use crate::application::session_commands::MoveInput;
use crate::application::{app::App, bridge_access::require_tree_host, session_edit::subtree};
use crate::server::error::ApiError;
use axum::{
  Json,
  extract::{Path, State},
  http::{HeaderMap, StatusCode, header::IF_MATCH},
};
use serde_json::Value;
use std::sync::Arc;

pub async fn update_session(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  headers: HeaderMap,
  Json(input): Json<Value>,
) -> Result<Json<Value>, ApiError> {
  Ok(Json(
    session_commands::update_session(
      app,
      id,
      headers
        .get(IF_MATCH)
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()
        .map_err(|_| ApiError::invalid("If-Match must contain valid header text"))?,
      input,
    )
    .await?,
  ))
}
pub async fn set_parent(
  State(app): State<Arc<App>>,
  super::bridge::ManagementActor(actor): super::bridge::ManagementActor,
  Path(id): Path<String>,
  Json(input): Json<Value>,
) -> Result<Json<Value>, ApiError> {
  let object = input
    .as_object()
    .filter(|o| o.len() == 1)
    .ok_or_else(|| ApiError::invalid("expected {parent: string or null}"))?;
  let parent = match object.get("parent") {
    Some(Value::String(id)) => Some(id.clone()),
    Some(Value::Null) => None,
    _ => return Err(ApiError::invalid("expected {parent: string or null}")),
  };
  Ok(Json(session_commands::set_parent(app, id, parent, actor).await?))
}
#[derive(serde::Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct DeleteOptions {
  archive: bool,
  force: bool,
  recursive: bool,
  revision: Option<String>,
}
pub async fn delete_preview(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
  require_tree_host(&app, super::bridge::management_bearer(&headers)?).await?;
  Ok(Json(subtree::preview(app, id).await?))
}
pub async fn delete_session(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
  axum::extract::Query(options): axum::extract::Query<DeleteOptions>,
  headers: HeaderMap,
) -> Result<axum::response::Response, ApiError> {
  use axum::response::IntoResponse;
  if options.recursive {
    require_tree_host(&app, super::bridge::management_bearer(&headers)?).await?;
    if options.force || options.archive {
      return Err(ApiError::invalid("recursive delete cannot be combined with force or archive"));
    }
    let revision = options
      .revision
      .filter(|r| !r.trim().is_empty())
      .ok_or_else(|| ApiError::invalid("recursive delete requires a preview revision"))?;
    subtree::remove(app, id, revision).await?;
    return Ok(StatusCode::NO_CONTENT.into_response());
  }
  if options.revision.is_some() {
    return Err(ApiError::invalid("revision requires recursive delete"));
  }
  if options.archive && options.force {
    return Err(ApiError::invalid("force is not available for archives"));
  }
  if options.archive {
    let actor = super::bridge::management_actor(&app, &headers).await?;
    return Ok(super::archives::archive_as(&app, id, actor).await?.into_response());
  }
  session_commands::delete_session(app, id, options.force).await?;
  Ok(StatusCode::NO_CONTENT.into_response())
}
pub async fn batch_delete_sessions(
  State(app): State<Arc<App>>,
  Json(input): Json<session_commands::BatchDeleteSessions>,
) -> Result<Json<Value>, ApiError> {
  Ok(Json(session_commands::batch_delete_sessions(app, input).await?))
}
pub async fn cancel_input(
  State(app): State<Arc<App>>,
  Path((id, entry)): Path<(String, usize)>,
) -> Result<StatusCode, ApiError> {
  session_commands::cancel_input(app, (id, entry)).await?;
  Ok(StatusCode::NO_CONTENT)
}
pub async fn move_input(
  State(app): State<Arc<App>>,
  Path((id, entry)): Path<(String, usize)>,
  Json(input): Json<MoveInput>,
) -> Result<StatusCode, ApiError> {
  session_commands::move_input(app, (id, entry), input).await?;
  Ok(StatusCode::NO_CONTENT)
}
pub async fn clear_context(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
  Ok(Json(session_commands::clear_context(app, id).await?))
}
pub async fn fork(
  State(app): State<Arc<App>>,
  Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
  Ok((StatusCode::CREATED, Json(session_commands::fork(app, id).await?)))
}
