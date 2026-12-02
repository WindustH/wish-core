//! Configured model services, catalog and account queries, and direct model calls.
use crate::application::error::ApplicationError;
use crate::application::{
  app::App,
  provider::{Auth, Provider},
};
pub use crate::executor::model::{CallResponse as ModelReply, ModelStream as ModelReplyStream};
use crate::protocol::{Request, UpstreamCompactionRequest, model_list::ModelListQuery};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// Direct calls have no session affinity. Each starts in configured order.
fn slot(provider: &Provider, index: usize, alternate: bool) -> super::provider::ModelClient {
  provider
    .accounts
    .get(index)
    .map_or(&provider.client, |s| &s.client)
    .clone()
    .with_alternate(alternate)
}
pub async fn list(app: Arc<App>) -> Value {
  json!({"items":app.get_providers().values().map(|p|p.describe()).collect::<Vec<_>>()})
}
pub async fn get(app: Arc<App>, id: String) -> Result<Value, ApplicationError> {
  Ok(app.get_provider(&id)?.describe())
}

pub async fn count(app: Arc<App>, id: String, request: Request) -> Result<Value, ApplicationError> {
  let provider = app.get_provider(&id)?;
  let count = app
    .lifecycle
    .until_shutdown(provider.route(Some(&request.model), &Default::default(), |i, a| {
      let c = slot(&provider, i, a);
      let r = &request;
      async move { c.count_tokens(r).await }
    }))
    .await??;
  Ok(json!(count))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactInput {
  pub model: String,
  pub conversation: Vec<crate::protocol::Message>,
}
pub async fn compact(
  app: Arc<App>,
  id: String,
  input: CompactInput,
) -> Result<Value, ApplicationError> {
  let provider = app.get_provider(&id)?;
  let request = UpstreamCompactionRequest {
    model: input.model,
    conversation: input.conversation,
    tools: Vec::new(),
    tool_choice: None,
    reasoning: None,
    cache: None,
  };
  let compaction = app
    .lifecycle
    .until_shutdown(provider.route(Some(&request.model), &Default::default(), |i, a| {
      let c = slot(&provider, i, a);
      let r = &request;
      async move { c.compact_upstream(r).await }
    }))
    .await??;
  Ok(json!(compaction))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogQuery {
  cursor: Option<String>,
  limit: Option<u32>,
}
pub async fn models(
  app: Arc<App>,
  id: String,
  query: CatalogQuery,
) -> Result<Value, ApplicationError> {
  catalog_page(&app, &*app.get_provider(&id)?, query).await
}
/// A provider not saved yet, as the first-run setup holds it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DraftCatalog {
  /// The id it would be saved under. A configured provider of this id lends the secrets the page
  /// sends back redacted.
  id: String,
  provider: Value,
  accounts: Option<Value>,
  cursor: Option<String>,
  limit: Option<u32>,
}
/// The models a provider that is not saved yet offers, read with what the page entered: the setup
/// lists them to choose from, and a refused key shows before anything is saved.
pub async fn draft_models(app: Arc<App>, draft: DraftCatalog) -> Result<Value, ApplicationError> {
  let provider =
    app.config_file.lock().await.read_draft_provider(&draft.id, draft.provider, draft.accounts)?;
  catalog_page(&app, &provider, CatalogQuery { cursor: draft.cursor, limit: draft.limit }).await
}
async fn catalog_page(
  app: &App,
  provider: &Provider,
  query: CatalogQuery,
) -> Result<Value, ApplicationError> {
  let path = provider.config.model_list_path.as_deref().ok_or_else(|| {
    ApplicationError::invalid("model_list_path is not configured")
      .with_code("provider.model_catalog_not_configured")
  })?;
  let mut page = ModelListQuery::first(
    provider.config.model_list_base_url.as_deref().unwrap_or(&provider.config.base_url),
    path,
  );
  page.unauthenticated = matches!(provider.config.auth, Auth::None);
  page.cursor = query.cursor;
  if let Some(limit) = query.limit {
    super::pagination::validate_limit(limit as usize, 1000)?;
    page.page_size = limit;
  }
  // Cached while fresh, and one fetch in flight at a time; see the model_catalog module.
  let catalog = app
    .lifecycle
    .until_shutdown(provider.route(None, &Default::default(), |i, a| {
      let c = slot(provider, i, a);
      let q = &page;
      async move { c.get_model_list(q).await }
    }))
    .await?
    .map_err(|error| {
      let catalog_unsupported = provider.config.model_list.is_none()
        && matches!(error, crate::protocol::error::Error::Unsupported { .. });
      let error = ApplicationError::from(error);
      if catalog_unsupported {
        error.with_code("provider.model_catalog_unsupported")
      } else {
        error
      }
    })?;
  let items: Vec<_> = catalog
    .models
    .into_iter()
    .map(|m| {
      json!({
        "id": m.id,
        "name": m.name,
        "owner": m.owner,
        "created_at": m.created_at,
        "context_window": m.context_window,
        "max_output_tokens": m.max_output_tokens,
        "supports_reasoning": m.supports_reasoning,
        "reasoning_efforts": m.reasoning_efforts.as_ref().map(|levels| levels.iter()
          .map(|level| (level.clone(), json!(level))).collect::<serde_json::Map<_, _>>()),
        "default_reasoning_effort": m.default_reasoning_effort,
        "reasoning_required": m.reasoning_efforts.as_ref().map(|levels| !levels.is_empty() && !levels.iter().any(|level| level == "none")),
      })
    })
    .collect();
  Ok(json!({
    "protocol": catalog.protocol.get_id(),
    "items": items,
    "next_cursor": catalog.next_cursor,
    "warnings": catalog.warnings,
  }))
}
pub async fn account(app: Arc<App>, id: String) -> Result<Value, ApplicationError> {
  let provider = app.get_provider(&id)?;
  // An account reading has a fixed path on its service's host. The provider's base URL is where
  // conversations go and often carries a path of its own, so it never stands in for that host.
  let host = provider.config.account_state_base_url.as_deref();
  if provider.accounts.len() <= 1 {
    let state = app.lifecycle.until_shutdown(provider.client.get_account_state(host)).await??;
    let mut value = json!(state);
    if let Some(slot) = provider.accounts.first() {
      let cooldowns = provider.cooldowns.snapshot_account(&slot.account_id);
      if !cooldowns.is_empty() {
        value["cooldowns"] = json!(cooldowns);
      }
    }
    return Ok(value);
  }
  let readings = app
    .lifecycle
    .until_shutdown(futures_util::future::join_all(
      provider
        .accounts
        .iter()
        .map(|slot| slot.client.clone().with_alternate(true))
        .map(|client| async move { client.get_account_state(host).await }),
    ))
    .await?;
  let mut result =
    readings.iter().find_map(|r| r.as_ref().ok()).map_or_else(|| json!({}), |s| json!(s));
  let members = provider.accounts.iter().zip(readings).map(|(slot, reading)| {
    let cooldowns = provider.cooldowns.snapshot_account(&slot.account_id);
    let until = cooldowns.iter().map(|c| c.until_ms).max();
    let failure = reading.as_ref().err().map(|e| ApplicationError::from(e.clone()).diagnostic());
    let (error, code, details) = super::error::Diagnostic::parts(failure.as_ref());
    json!({
      "account_id": slot.account_id,
      "name": slot.name,
      "state": reading.as_ref().ok(),
      "error": error,
      "error_code": code,
      "error_details": details,
      "cooldown_until": until,
      "cooldowns": cooldowns,
    })
  });
  result["accounts"] = Value::Array(members.collect());
  Ok(result)
}

pub async fn call(
  app: Arc<App>,
  id: String,
  request: Request,
) -> Result<ModelReply<impl ModelReplyStream>, ApplicationError> {
  app.lifecycle.require_open()?;
  let provider = app.get_provider(&id)?;
  let response = app
    .lifecycle
    .until_shutdown(provider.route(Some(&request.model), &Default::default(), |i, a| {
      let c = slot(&provider, i, a);
      let r = &request;
      async move { c.call(r).await }
    }))
    .await??;
  Ok(response)
}
