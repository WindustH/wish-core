//! Ordered user content. Editor tokens refer to session-local uploaded blobs;
//! original text and the display order remain in metadata for queue editing.
use crate::{
  application::error::ApplicationError,
  protocol::{ContentBlock, Message},
  session::InputMode,
  storage::blobs::{self, is_blob_id},
};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};

// This milestone tests the shared queue and its run isolation. Production enablement requires
// a release/admission policy and data-format integration, not just parsing the wire discriminant.
pub const QUEUE_MODE_AVAILABLE: bool = cfg!(feature = "queued-delivery-isolation-tests");

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Attachment {
  pub id: String,
  pub kind: String,
  pub name: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  byte_count: Option<usize>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  dimensions: Option<(u32, u32)>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub placeholder: Option<String>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
  #[serde(default, skip_serializing)]
  pub request_id: Option<String>,
  // Omitted and explicit steer share the same request fingerprint as older clients.
  #[serde(default, skip_serializing_if = "InputMode::is_steer")]
  pub mode: InputMode,
  #[serde(default)]
  // Legacy clients may still send this hint; backend run policy is authoritative.
  #[serde(rename = "background_shell", skip_serializing)]
  pub _background_shell: bool,
  pub text: String,
  #[serde(default)]
  pub attachments: Vec<Attachment>,
  #[serde(default)]
  pub metadata: Value,
}
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part {
  Text { text: String },
  Attachment { index: usize },
}
fn ordered_parts(input: &Input) -> Result<Vec<Part>, ApplicationError> {
  let mut tokens = HashSet::new();
  let mut occurrences = Vec::new();
  for (index, attachment) in input.attachments.iter().enumerate() {
    if let Some(token) = &attachment.placeholder {
      let prefix = format!("<{}-", attachment.kind);
      let digest = token.strip_prefix(&prefix).and_then(|s| s.strip_suffix('>'));
      if !matches!(attachment.kind.as_str(), "image" | "file")
        || !digest.is_some_and(|s| is_blob_id(s) && s == attachment.id)
        || !tokens.insert(token)
      {
        return Err(ApplicationError::invalid("invalid or duplicate attachment placeholder"));
      }
      for (offset, _) in input.text.match_indices(token) {
        occurrences.push((offset, token.len(), index));
      }
    }
  }
  occurrences.sort_unstable_by_key(|item| item.0);
  let mut parts = Vec::new();
  let mut offset = 0;
  for (start, length, index) in occurrences {
    if start > offset {
      parts.push(Part::Text { text: input.text[offset..start].into() });
    }
    parts.push(Part::Attachment { index });
    offset = start + length;
  }
  if offset < input.text.len() {
    parts.push(Part::Text { text: input.text[offset..].into() });
  }
  // Older clients attach images without editor tokens; preserve their order.
  for (index, attachment) in input.attachments.iter().enumerate() {
    if attachment.placeholder.is_none() {
      parts.push(Part::Attachment { index });
    }
  }
  Ok(parts)
}

/// The message an input makes, its attachments read from the session's blobs.
pub async fn message(blob_dir: &Path, mut input: Input) -> Result<Message, ApplicationError> {
  if input.text.len() > 2 * 1024 * 1024
    || input.metadata.to_string().len() > 64 * 1024
    || input.attachments.len() > 32
  {
    return Err(ApplicationError::invalid(
      "input exceeds limits: text 2 MiB, metadata 64 KiB, attachments 32",
    ));
  }
  let parts = ordered_parts(&input)?;
  let mut expanded_bytes = 0usize;
  let mut attachments = Vec::new();
  for attachment in &mut input.attachments {
    if !is_blob_id(&attachment.id) {
      return Err(ApplicationError::invalid("invalid attachment id"));
    }
    let blob = blobs::read_description(blob_dir, &attachment.id).await?;
    let uses = parts
      .iter()
      .filter(|part| matches!(part, Part::Attachment { index } if *index == attachments.len()))
      .count();
    // Ordinary files stay as path references; only images are materialized into the request.
    // Count one retained copy even when a removed editor token no longer references the image.
    if attachment.kind == "image" {
      expanded_bytes = expanded_bytes.saturating_add(blob.byte_count.saturating_mul(uses.max(1)));
      if expanded_bytes > 128 * 1024 * 1024 {
        return Err(ApplicationError::invalid("expanded input images exceed 128 MiB"));
      }
    }
    attachment.byte_count = Some(blob.byte_count);
    let block = match attachment.kind.as_str() {
      "image" => {
        if !blob.mime_type.starts_with("image/") {
          return Err(ApplicationError::invalid(
            "attachment is not a supported image; supported formats: PNG, JPEG, GIF, WebP, BMP, TIFF; convert HEIF/HEIC and AVIF with a compatible decoder first",
          ));
        }
        let prepared = crate::utils::model_image::prepare_file(std::path::Path::new(&blob.path))
          .await
          .map_err(ApplicationError::invalid)?;
        attachment.dimensions = Some(prepared.dimensions);
        let directory = blob_dir.to_path_buf();
        crate::utils::blocking::io(move || {
          blobs::save_image_bytes(&directory, &prepared.bytes)?;
          Ok::<_, crate::storage::repository_error::RepositoryError>(ContentBlock::ImageRef {
            mime_type: prepared.mime.into(),
            blob_id: blobs::blob_id(&prepared.bytes),
            byte_count: prepared.bytes.len(),
          })
        })
        .await
        .map_err(ApplicationError::internal)??
      }
      "file" => {
        let directory = blob_dir.to_path_buf();
        let id = attachment.id.clone();
        let path = blob.path.clone();
        let (alias, path) = super::error::blocking(move || {
          let aliases = super::env_aliases::Aliases::open(&directory)?;
          Ok((aliases.blob(&id)?, aliases.shorten(&path)))
        })
        .await?;
        ContentBlock::Text {
          text: format!("[File {alias}] Attached file {}: {}", json!(attachment.name), json!(path)),
        }
      }
      _ => return Err(ApplicationError::invalid("attachment kind must be image or file")),
    };
    attachments.push(block);
  }
  let content: Vec<_> = parts
    .iter()
    .map(|part| match part {
      Part::Text { text } => ContentBlock::Text { text: text.clone() },
      Part::Attachment { index } => attachments[*index].clone(),
    })
    .collect();
  if content.is_empty() {
    return Err(ApplicationError::invalid("message is empty"));
  }
  let mut metadata = json!({"custom":input.metadata,"attachments":input.attachments,"input_text":input.text,"input_parts":parts});
  if let Some(id) = input.request_id {
    metadata["input_request_id"] = json!(id);
  }
  let directory = blob_dir.to_path_buf();
  let library_metadata = metadata.clone();
  super::error::blocking(move || {
    Ok(blobs::library::record_input(&directory, super::library::attachments(&library_metadata))?)
  })
  .await?;
  let mut message = Message::User { content, metadata };
  super::model_images::retain_input(blob_dir, &mut message).await?;
  Ok(message)
}

/// The first input travels with session creation, so rejected uploads cannot leave empty sessions.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InitialInput {
  pub request_id: String,
  pub text: String,
  #[serde(default)]
  pub attachments: Vec<InitialAttachment>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InitialAttachment {
  pub kind: String,
  pub name: Option<String>,
  pub placeholder: Option<String>,
  pub data_base64: Option<String>,
  pub id: Option<String>,
}
impl InitialInput {
  pub async fn prepare(self, directory: &Path) -> Result<Message, ApplicationError> {
    let mut attachments = Vec::new();
    for item in self.attachments {
      let blob = match (item.id, item.data_base64) {
        (Some(id), None) if is_blob_id(&id) => blobs::read_description(directory, &id).await?,
        (None, Some(data)) => {
          let bytes = base64::engine::general_purpose::STANDARD
            .decode(&data)
            .map_err(|_| ApplicationError::invalid("attachment data is not valid base64"))?;
          blobs::save_upload(directory, &bytes).await?
        }
        _ => {
          return Err(ApplicationError::invalid(
            "attachment requires exactly one valid id or data_base64",
          ));
        }
      };
      attachments.push(Attachment {
        id: blob.id,
        kind: item.kind,
        name: item.name,
        placeholder: item.placeholder,
        byte_count: Some(blob.byte_count),
        dimensions: None,
      });
    }
    message(
      directory,
      Input {
        request_id: Some(self.request_id),
        mode: InputMode::Steer,
        text: self.text,
        attachments,
        metadata: Value::Null,
        _background_shell: false,
      },
    )
    .await
  }
}
