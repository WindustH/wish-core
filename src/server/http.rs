//! The HTTP API: the routes, and the layers every request passes - the checks a server without a
//! token makes (see [`web`]), cross-origin rules and the bearer token. Everything lives under
//! `/api` except the unauthenticated `/health` and `/version`; other paths are the web app's.
mod api_contract;
mod archives;
mod ask;
mod bridge;
mod browser;
mod conditional;
mod config;
pub(crate) mod content;
mod directories;
mod folders;
mod history;
mod image_preview;
mod library;
mod manage;
mod mcp;
mod media;
mod media_grant;
mod naming;
mod pdf_preview;
mod peers;
mod providers;
mod search;
mod sessions;
mod skills;
mod sse;
mod status;
mod storage;
mod tasks;
mod terminal;
pub mod tool_commands;
mod usage;
mod website;
use crate::application::{app::App, presets};
use crate::server::{
  browser_login, copilot_login,
  web::{self, WebFront},
};
use axum::{
  Extension, Json, Router,
  extract::{Request, State},
  http::{HeaderValue, Method, StatusCode, header},
  middleware::{self, Next},
  response::{IntoResponse, Response},
  routing::{delete, get, patch, post, put},
};
use serde_json::{Value, json};
use std::sync::Arc;

pub fn build_router(app: Arc<App>, front: Arc<WebFront>) -> Router {
  let preview_proxy = website::Proxy::new(app.clone());
  let operator = Router::new()
    .route("/sessions/{id}/delete-preview",get(manage::delete_preview))
    .route("/sessions/{id}/export", post(archives::export))
    .route("/exports/{id}", get(archives::download_export))
    .route("/archives", get(archives::list))
    .route("/archives/{id}", get(archives::detail).delete(archives::remove))
    .route("/archives/{id}/download-grant", post(archives::download_grant))
    .route("/archives/{id}/download", get(archives::download))
    .route("/archives/{id}/restore-preview",get(archives::restore_preview))
    .route("/archives/{id}/restore",post(archives::restore).layer(axum::extract::DefaultBodyLimit::max(8192)))
    .route("/archive-restores/{id}",get(archives::restore_status))
    .route("/status", get(status::status))
    .route("/events", get(status::events))
    .route("/storage", get(storage::storage))
    .route("/storage/sessions", get(storage::session_storage))
    .route("/storage/sessions/{id}/preview", get(storage::session_preview))
    .route("/storage/prune", post(storage::prune))
    .route("/storage/detail", get(storage::detail))
    .route("/storage/prune-usage", post(storage::prune_usage))
    .route("/usage", get(usage::global_usage))
    .route("/usage/series", get(usage::global_series))
    .route("/usage/daily", get(usage::global_daily))
    .route("/sessions/{id}/usage", get(usage::session_usage))
    .route("/sessions/{id}/usage/series", get(usage::session_series))
    .route("/sessions/{id}/usage/daily", get(usage::session_daily))
    .route("/config", get(config::get).put(config::save))
    .route("/proxy-environment", get(config::proxy_environment))
    .route("/shells", get(config::shells))
    .route("/defaults", get(config::defaults))
    .route("/directories", get(directories::list))
    .route("/provider-presets", get(|| async { Json(presets::provider_presets()) }))
    .route("/search-presets", get(|| async { Json(presets::search_presets()) }))
    .route(
      "/image-presets",
      get(|| async {
        Json(serde_json::json!({"extension_account_pools":true,"presets": crate::application::image_generation::presets()}))
      }),
    )
    .route("/fetch-presets", get(|| async { Json(crate::application::fetch::presets()) }))
    .route("/fetch/providers", get(search::fetch_list))
    .route("/fetch/providers/{id}/check", post(search::fetch_check))
    .route("/image-generation", get(search::images))
    .route("/video-generation", get(search::videos))
    .route("/audio-generation", get(search::audio))
    .route("/audio-transcription", get(search::asr))
    .route("/search", get(search::list))
    .route("/fetch", get(search::fetch_list))
    .route("/search/providers", get(search::list))
    .route("/search/providers/{id}/check", post(search::check))
    .route("/providers", get(providers::list))
    .route("/provider-draft/models", post(providers::draft_models))
    .route("/providers/{id}", get(providers::get))
    .route("/providers/{id}/models", get(providers::models))
    .route("/providers/{id}/account", get(providers::account))
    .route(
      "/providers/{id}/chatgpt-login",
      post(browser_login::start_chatgpt).get(browser_login::status_chatgpt),
    )
    .route("/providers/{id}/chatgpt-login/complete", post(browser_login::complete_chatgpt))
    .route(
      "/providers/{id}/google-login",
      post(browser_login::start_google).get(browser_login::status_google),
    )
    .route("/providers/{id}/google-login/complete", post(browser_login::complete_google))
    .route("/providers/{id}/copilot-login", post(copilot_login::start).get(copilot_login::status))
    .route("/providers/{id}/call", post(providers::call))
    .route("/providers/{id}/count-tokens", post(providers::count))
    .route("/providers/{id}/compact", post(providers::compact))
    .route("/session-drafts/{id}/blobs", post(content::upload_draft))
    .route("/sessions", get(sessions::list).post(sessions::create))
    .route("/sessions/batch-delete", post(manage::batch_delete_sessions))
    .route(
      "/sessions/{id}",
      get(sessions::get).patch(manage::update_session).delete(manage::delete_session),
    )
    .route("/conversations", get(sessions::conversations))
    .route("/conversations/move", post(folders::move_entries))
    .route("/conversations/pin", post(folders::pin))
    .route("/folders", get(folders::list).post(folders::create))
    .route("/folders/{id}/preview", get(folders::preview))
    .route("/folders/{id}/archive", post(folders::archive))
    .route("/folders/{id}", patch(folders::rename).delete(folders::delete))
    .route("/sessions/{id}/generate-name", post(naming::generate))
    .route("/sessions/{id}/fork", post(manage::fork))
    .route("/sessions/{id}/context/clear", post(manage::clear_context))
    .route("/sessions/{id}/context/inspect", get(sessions::inspect_context))
    .route("/sessions/{id}/environment", get(sessions::environment))
    .route("/sessions/{id}/messages", post(sessions::enqueue))
    .route("/sessions/{id}/input", post(content::input))
    .route("/sessions/{id}/completion-seen", post(sessions::completion_seen))
    .route("/sessions/{id}/queue/{entry}", delete(manage::cancel_input).patch(manage::move_input))
    .route("/sessions/{id}/websites", post(website::create))
    .route("/sessions/{id}/blobs/{blob}/website", post(website::open))
    .route("/sessions/{id}/blobs/{blob}/website/{label}", delete(website::close))
    .route("/sessions/{id}/blobs/link", post(content::link))
    .route("/sessions/{id}/blobs", get(content::list).post(content::upload))
    .route("/sessions/{id}/library/folders", post(content::create_folder))
    .route("/sessions/{id}/library/link", post(library::link_path))
    .route("/sessions/{id}/library/folders/link", post(library::link))
    .route(
      "/sessions/{id}/library/folders/{folder}/children",
      get(library::browse).patch(library::rename_child),
    )
    .route("/sessions/{id}/library/folders/{folder}/open", post(library::open_child))
    .route("/sessions/{id}/library/bookmarks", get(library::bookmarks).post(library::add_bookmark))
    .route(
      "/sessions/{id}/library/bookmarks/{bookmark}",
      patch(library::rename_bookmark).delete(library::delete_bookmark),
    )
    .route(
      "/sessions/{id}/library/folders/{folder}",
      patch(content::rename_folder).delete(content::delete_folder),
    )
    .route("/sessions/{id}/library/move", post(content::move_library_items))
    .route("/sessions/{id}/library/batch", post(content::batch_library))
    .route("/sessions/{id}/library/cleanup", post(content::cleanup_library))
    .route(
      "/media-presets",
      get(|| async {
        Json(serde_json::json!({"extension_account_pools":true,"presets": crate::application::media_generation::presets()}))
      }),
    )
    .route("/sessions/{id}/blobs/{blob}", get(content::download).delete(content::delete))
    .route("/sessions/{id}/blobs/{blob}/meta", get(content::metadata))
    .route("/sessions/{id}/blobs/{blob}/library", patch(content::update_library))
    .route("/sessions/{id}/blobs/{blob}/image", get(image_preview::preview))
    .route("/sessions/{id}/blobs/{blob}/pdf", get(pdf_preview::info))
    .route("/sessions/{id}/blobs/{blob}/pdf/page", get(pdf_preview::page))
    .route("/sessions/{id}/media/{kind}/{job}/status", post(media::status))
    .route("/sessions/{id}/blobs/{blob}/playback", post(media_grant::grant))
    .route("/sessions/{id}/config", put(sessions::set_config))
    .route("/sessions/{id}/metadata", put(sessions::set_metadata))
    .route("/sessions/{id}/tasks/background-shell", post(tasks::background_foreground))
    .route("/sessions/{id}/terminal", post(terminal::request))
    .route("/sessions/{id}/terminal/connect", post(terminal::ticket))
    .route("/sessions/{id}/browser/connect", post(browser::ticket))
    .route("/sessions/{id}/tasks", get(tasks::list).post(tasks::user))
    .route("/sessions/{id}/cwd", put(sessions::set_working_directory))
    .route("/sessions/{id}/shell", put(sessions::set_shell))
    .route("/sessions/{id}/tools", put(sessions::set_tools))
    .route("/sessions/{id}/answer", post(sessions::answer))
    .route("/sessions/{id}/ask", post(ask::ask))
    .route("/sessions/{id}/run", post(sessions::run))
    .route("/sessions/{id}/interrupt", post(sessions::interrupt))
    .route("/sessions/{id}/compact", post(sessions::compact))
    .route("/sessions/{id}/events", get(sessions::events))
    .route("/sessions/{id}/entries", get(sessions::entries))
    .route("/sessions/{id}/entries/{entry}", get(sessions::entry_detail))
    .route("/sessions/{id}/queue", get(sessions::queue))
    .route("/sessions/{id}/generations", get(sessions::generations))
    .route("/sessions/{id}/generations/{generation}", get(sessions::generation_detail))
    .route("/sessions/{id}/generations/{generation}/entries", get(sessions::generation_entries))
    .route("/sessions/{id}/generations/{generation}/structure", get(sessions::generation_structure))
    .route("/sessions/{id}/calls", get(sessions::calls))
    .route("/sessions/{id}/history", get(history::timeline))
    .route("/sessions/{id}/history/query", post(history::query))
    .route("/sessions/{id}/history/replies", post(history::replies))
    .route("/sessions/{id}/history/{sequence}", get(history::read))
    .route("/mcp/servers", get(mcp::list))
    .route("/skills", get(skills::list))
    .route("/skills/{name}", get(skills::show))
    .route("/mcp/servers/{id}/check", post(mcp::check));
  // These two mutations verify an operator or a live shell bearer before reading the body.
  let mixed = Router::new()
    .route("/sessions/{id}/parent", post(manage::set_parent))
    .route("/sessions/{id}/archive", post(archives::archive));
  let sockets = Router::new()
    .route("/sessions/{id}/terminal/socket", get(terminal::upgrade))
    .route("/sessions/{id}/browser/socket", get(browser::upgrade));
  let scoped = Router::new()
    // The bridge a session's shell reaches its MCP servers through checks that session's own token
    // instead of the application's.
    .route(
      "/sessions/{id}/commands/{name}",
      get(tool_commands::describe).post(tool_commands::execute),
    )
    .route("/sessions/{id}/task", post(tasks::session))
    .route("/sessions/{id}/mcp/servers", get(mcp::servers))
    .route("/sessions/{id}/mcp/tool", get(mcp::tool))
    .route("/sessions/{id}/mcp/call", post(mcp::call))
    .route("/sessions/{id}/skills", get(skills::session_list))
    .route("/sessions/{id}/skills/{name}", get(skills::session_show))
    .route("/sessions/{id}/peers", get(peers::list).post(peers::create))
    .route(
      "/sessions/{id}/peers/{target}",
      get(peers::show).patch(peers::configure).delete(peers::delete),
    )
    .route("/sessions/{id}/peers/{target}/send", post(peers::send))
    .route("/sessions/{id}/peers/{target}/parent", post(peers::set_parent))
    .route("/sessions/{id}/peers/{target}/archive", post(peers::archive));
  use api_contract::Surface;
  let refuse_old =
    middleware::from_fn_with_state((app.clone(), Surface::Legacy), api_contract::gate);
  let require_v1 = middleware::from_fn_with_state((app.clone(), Surface::V1), api_contract::gate);
  let discovery = Router::new().route("/version", get(version)).route_layer(require_v1.clone());
  let legacy = operator
    .clone()
    .route_layer(refuse_old)
    .merge(discovery)
    .merge(mixed.clone().layer(Extension(Surface::Legacy)))
    .merge(sockets.clone())
    .merge(scoped);
  let paired =
    operator.route_layer(require_v1).merge(mixed.layer(Extension(Surface::V1))).merge(sockets);
  let apis = Router::new()
    .nest("/api/v1", paired)
    .nest("/api", legacy)
    .layer(middleware::from_fn(compress_json))
    .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024));
  Router::new()
    .merge(apis)
    .route("/health", get(|| async { Json(json!({"status":"ok"})) }))
    .route("/version", get(version))
    .fallback({
      let front = front.clone();
      move |request: Request| async move { web::serve(&front, request).await }
    })
    .layer(middleware::from_fn_with_state(app.clone(), cross_origin))
    .layer(middleware::from_fn_with_state(front, web::guard))
    .layer(middleware::from_fn_with_state(preview_proxy, website::dispatch))
    .with_state(app)
}
async fn version() -> impl IntoResponse {
  (
    [(header::CACHE_CONTROL, "no-store")],
    Json(json!({
      "name": "wish",
      "version": env!("CARGO_PKG_VERSION"),
      "input_request_id": true,
      "input_queue_mode": true,
      "session_custom_instructions": true,
      "api_contract": api_contract::VERSION,
    })),
  )
}
/// Pages from other origins may call a server that requires a token: they cannot
/// act without knowing it. A server without one answers its own origin only, so
/// an arbitrary web page cannot drive a local agent through the visitor's browser.
async fn cross_origin(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
  if app.bearer_token.is_none() || !request.headers().contains_key(header::ORIGIN) {
    return next.run(request).await;
  }
  let preflight = request.method() == Method::OPTIONS
    && request.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
  let private_network = request.headers().contains_key("access-control-request-private-network");
  let mut response =
    if preflight { StatusCode::NO_CONTENT.into_response() } else { next.run(request).await };
  let headers = response.headers_mut();
  headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
  if preflight {
    headers.insert(
      header::ACCESS_CONTROL_ALLOW_METHODS,
      HeaderValue::from_static("GET, HEAD, POST, PUT, PATCH, DELETE"),
    );
    headers.insert(
      header::ACCESS_CONTROL_ALLOW_HEADERS,
      HeaderValue::from_static(
        "authorization, content-type, if-match, last-event-id, x-wish-api-contract",
      ),
    );
    headers.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    // Chrome asks before a public page reaches a server on a private address.
    if private_network {
      headers.insert("access-control-allow-private-network", HeaderValue::from_static("true"));
    }
  }
  if headers.contains_key(image_preview::WIDTH) {
    headers.append(
      header::ACCESS_CONTROL_EXPOSE_HEADERS,
      HeaderValue::from_static(image_preview::EXPOSED_HEADERS),
    );
  }
  response
}
const GZIP_MIN_BYTES: usize = 1024;
const GZIP_CPU_POOL_BYTES: usize = 64 * 1024;
const GZIP_MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

async fn compress_json(request: Request, next: Next) -> Response {
  use axum::body::HttpBody as _;
  let want_gzip = accepts_gzip(request.headers());
  let head = request.method() == Method::HEAD;
  let response = next.run(request).await;
  if !want_gzip || head || !is_compressible_json(&response) {
    return response;
  }
  let (mut parts, body) = response.into_parts();
  // A range reply describes selected bytes of the stored representation, an attachment is saved
  // as produced, and a body without a known bounded size is a stream. Compressing any of them
  // would change the bytes the client asked for, or buffer a stream that has no end in sight.
  if parts.status == StatusCode::PARTIAL_CONTENT
    || parts.headers.contains_key(header::CONTENT_RANGE)
    || parts.headers.contains_key(header::CONTENT_DISPOSITION)
  {
    return Response::from_parts(parts, body);
  }
  if !body.size_hint().exact().is_some_and(|length| length <= GZIP_MAX_BODY_BYTES as u64) {
    return Response::from_parts(parts, body);
  }
  let Ok(bytes) = axum::body::to_bytes(body, GZIP_MAX_BODY_BYTES).await else {
    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
  };
  if bytes.len() < GZIP_MIN_BYTES {
    return Response::from_parts(parts, axum::body::Body::from(bytes));
  }
  let compressed = if bytes.len() >= GZIP_CPU_POOL_BYTES {
    let raw = bytes.clone();
    crate::utils::blocking::cpu(move || gzip_bytes(&raw)).await.ok().and_then(|res| res.ok())
  } else {
    gzip_bytes(&bytes).ok()
  };
  let Some(compressed) = compressed.filter(|out| out.len() < bytes.len()) else {
    return Response::from_parts(parts, axum::body::Body::from(bytes));
  };
  parts.headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
  parts.headers.insert(header::CONTENT_LENGTH, HeaderValue::from(compressed.len()));
  append_vary(&mut parts.headers, "Accept-Encoding");
  Response::from_parts(parts, axum::body::Body::from(compressed))
}

fn accepts_gzip(headers: &axum::http::HeaderMap) -> bool {
  for value in headers.get_all(header::ACCEPT_ENCODING) {
    let Ok(text) = value.to_str() else { continue };
    for item in text.split(',') {
      let mut parts = item.split(';');
      let Some(encoding) = parts.next().map(str::trim) else { continue };
      if !encoding.eq_ignore_ascii_case("gzip") {
        continue;
      }
      let mut q = 1.0_f32;
      for param in parts {
        let param = param.trim();
        if let Some(raw_q) = param.strip_prefix("q=").or_else(|| param.strip_prefix("Q="))
          && let Ok(parsed) = raw_q.trim().parse::<f32>()
        {
          q = parsed;
        }
      }
      if q > 0.0 {
        return true;
      }
    }
  }
  false
}

fn is_compressible_json(response: &Response) -> bool {
  let status = response.status();
  if status.is_informational()
    || status == StatusCode::NO_CONTENT
    || status == StatusCode::NOT_MODIFIED
  {
    return false;
  }
  if response.headers().contains_key(header::CONTENT_ENCODING) {
    return false;
  }
  let Some(content_type) =
    response.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
  else {
    return false;
  };
  content_type
    .split(';')
    .next()
    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
}

fn gzip_bytes(bytes: &[u8]) -> std::io::Result<Vec<u8>> {
  use flate2::{Compression, write::GzEncoder};
  use std::io::Write;
  let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 2), Compression::fast());
  encoder.write_all(bytes)?;
  encoder.finish()
}

fn append_vary(headers: &mut axum::http::HeaderMap, token: &'static str) {
  let already = headers
    .get_all(header::VARY)
    .iter()
    .filter_map(|v| v.to_str().ok())
    .flat_map(|s| s.split(','))
    .any(|item| item.trim().eq_ignore_ascii_case(token));
  if already {
    return;
  }
  if let Some(existing) = headers.get(header::VARY).and_then(|v| v.to_str().ok())
    && let Ok(merged) = HeaderValue::from_str(&format!("{existing}, {token}"))
  {
    headers.insert(header::VARY, merged);
    return;
  }
  headers.insert(header::VARY, HeaderValue::from_static(token));
}
