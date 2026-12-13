//! The ChatGPT subscription catalog includes visible models even when `supported_in_api` is false.

use serde_json::Value;

use crate::protocol::endpoint::codex::CLIENT_VERSION;
use crate::protocol::error::Error;
use crate::protocol::model_list::{Model, ModelListPage, ModelListProtocol, read_entries};

/// Reads the list body.
///
/// # Errors
///
/// Returns [`Error::Malformed`] when `models` is missing or is not an array.
pub fn parse(body: &Value) -> Result<ModelListPage, Error> {
  let (mut entries, mut warnings) = read_entries(body, "models", "slug", "codex")?;
  entries
    .retain(|(_, entry)| entry.get("visibility").is_none_or(|visibility| visibility == "list"));
  entries.sort_by_key(|(_, entry)| {
    let priority = entry["priority"].as_i64();
    (priority.is_none(), priority)
  });
  let mut models = Vec::with_capacity(entries.len());
  let mut omitted_metadata = false;
  for (id, entry) in entries {
    let efforts = entry["supported_reasoning_levels"].as_array().map(|levels| {
      levels
        .iter()
        .filter_map(|level| level["effort"].as_str().map(str::to_owned))
        .collect::<Vec<_>>()
    });
    omitted_metadata |=
      ["description", "token_budget", "model_messages"].iter().any(|key| entry.get(key).is_some());
    models.push(Model {
      name: entry["display_name"].as_str().map(str::to_owned),
      context_window: entry["context_window"].as_u64(),
      input_modalities: entry["input_modalities"]
        .as_array()
        .map(|values| values.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
      supports_reasoning: efforts.as_ref().map(|levels| levels.iter().any(|level| level != "none")),
      reasoning_efforts: efforts,
      default_reasoning_effort: entry["default_reasoning_level"].as_str().map(str::to_owned),
      ..Model::new(id)
    });
  }
  if omitted_metadata {
    warnings.push(
      "additional Codex metadata (description, token_budget or model_messages) omitted".to_owned(),
    );
  }
  Ok(ModelListPage {
    protocol: ModelListProtocol::OpenAiCodexModels,
    models,
    next_cursor: None,
    warnings,
  })
}

/// The query of a page: the client version, and nothing else.
pub(crate) fn build_page_query() -> Vec<(String, String)> {
  vec![("client_version".to_owned(), CLIENT_VERSION.to_owned())]
}
