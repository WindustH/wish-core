//! The OpenAI-compatible list: `{object, data: [{id, object, created, owned_by}]}`.
//!
//! Conversions:
//! - `data[].id` is the id, `owned_by` is `owner`, and `created` is `created_at`, read with
//!   `read_scalar_text` so a gateway writing a string does not lose the timestamp.
//! - `context_length` is read as `context_window` where a gateway adds it; the standard entry has
//!   none, and a model listed without a size is still a model.
//! - `last_id` becomes `next_cursor` when `has_more` is true, and `build_page_query` sends it
//!   back as `after`.
//!
//! Constraints:
//! - The body is only a list when `data` is an array, and an entry without an id is dropped: a model
//!   that cannot be called is not a model.
//! - The standard envelope does not paginate, so `after` is only ever sent once a gateway has handed
//!   a cursor over - an id on its own promises no next page.
//!
//! Trade-offs:
//! - Explicit modality arrays are authoritative. Sparse capability flags are hints, not a
//!   declaration that unmentioned modalities are disabled.
//! - `object` and `owned_by` are read from the entry rather than from the envelope, which is why
//!   every entry's owner is whatever its own entry said.

use serde_json::Value;

use crate::protocol::error::Error;
use crate::protocol::json_read::read_scalar_text;
use crate::protocol::model_list::{
  Model, ModelListPage, ModelListProtocol, read_entries, read_forward_cursor,
};

/// Reads the list body.
///
/// # Errors
///
/// Returns [`Error::Malformed`] when `data` is missing or is not an array.
pub fn parse(body: &Value) -> Result<ModelListPage, Error> {
  let (entries, mut warnings) = read_entries(body, "data", "id", "openai")?;
  let mut capabilities = false;
  let mut models = Vec::new();
  for (id, entry) in entries {
    for flag in ["supports_image_in", "supports_video_in", "supports_reasoning"] {
      capabilities |= entry.get(flag).is_some();
    }
    let input_modalities = entry["input_modalities"]
      .as_array()
      .map(|modes| modes.iter().filter_map(Value::as_str).map(str::to_owned).collect())
      .or_else(|| {
        let image = entry["supports_image_in"].as_bool()?;
        let mut modes = vec!["text".to_owned()];
        if image {
          modes.push("image".into());
        }
        if entry["supports_video_in"] == true {
          modes.push("video".into());
        }
        if entry["supports_audio_in"] == true {
          modes.push("audio".into());
        }
        Some(modes)
      });
    models.push(Model {
      input_modalities,
      owner: entry.get("owned_by").and_then(Value::as_str).map(str::to_owned),
      created_at: entry.get("created").and_then(read_scalar_text),
      context_window: entry.get("context_length").and_then(Value::as_u64),
      ..Model::new(id)
    });
  }
  if capabilities {
    warnings.push("sparse capability flags may not describe all supported modalities".to_owned());
  }
  Ok(ModelListPage {
    protocol: ModelListProtocol::OpenAiModels,
    models,
    next_cursor: read_forward_cursor(body),
    warnings,
  })
}

/// The query of a page: `after`, once a cursor exists to continue from.
pub(crate) fn build_page_query(cursor: Option<&str>) -> Vec<(String, String)> {
  cursor.map(|cursor| vec![("after".to_owned(), cursor.to_owned())]).unwrap_or_default()
}
