//! Projects stored images for a model call without changing the original context.
use crate::{
  protocol::error::Error,
  protocol::{ContentBlock, Message},
  storage::blobs,
};
use base64::Engine;
use serde_json::Value;
use std::{
  collections::BTreeMap,
  path::{Path, PathBuf},
};
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ImageProjection {
  Inspect,
  CountTokens,
  SendSuffix(usize),
  Send,
}

/// Materializes retained images within the model's capabilities and byte budget.
/// Returns admission decisions, never prompt text. When sending, legacy inline images
/// are retained as blobs; ordinary inputs were already saved at admission.
pub(super) async fn project_images(
  models: &BTreeMap<String, Value>,
  model: &str,
  blob_dir: &Path,
  rejected: bool,
  messages: &mut [Message],
  projection: ImageProjection,
) -> Result<(bool, Vec<ImageDelivery>), Error> {
  let unsupported = models
    .get(model)
    .and_then(|value| value["input_modalities"].as_array())
    .is_some_and(|values| !values.iter().any(|value| value == "image"));
  let mut images = false;
  let mut deliveries = Vec::new();
  let mut remaining = crate::utils::model_image::MAX_WIRE_BYTES;
  let source_paths: BTreeMap<String, String> = messages
    .iter()
    .filter_map(|message| {
      if let Message::ToolResult { name, call_id, content, .. } = message
        && name == "view_image"
        && let Some(path) = content["output"]["path"].as_str()
      {
        Some((call_id.clone(), path.to_owned()))
      } else {
        None
      }
    })
    .collect();
  // Prefer the newest images; older ones remain accessible through their file references.
  for (index, message) in messages.iter_mut().enumerate().rev() {
    let (from_view_image, source_path) = match message {
      Message::User { metadata, .. } if metadata["tool_name"] == "view_image" => {
        let call = metadata["tool_call_id"].as_str().or_else(|| metadata["call_id"].as_str());
        (
          true,
          call
            .and_then(|call| source_paths.get(call).cloned())
            .or_else(|| metadata["result"]["output"]["path"].as_str().map(str::to_owned)),
        )
      }
      _ => (false, None),
    };
    let content = match message {
      Message::User { content, .. }
      | Message::Assistant { content, .. }
      | Message::System { content, .. }
      | Message::Developer { content, .. } => content,
      _ => continue,
    };
    let mut projected = Vec::new();
    for block in std::mem::take(content).into_iter().rev() {
      let mut omitted = if unsupported {
        Some("model does not support images")
      } else if rejected {
        Some("image input rejected by upstream")
      } else {
        None
      };
      let (path, image) = match block {
        ContentBlock::ImageRef { blob_id, byte_count, mime_type, dimensions } => {
          if !blobs::is_blob_id(&blob_id) {
            return Err(Error::Build("invalid stored image reference".into()));
          }
          let path = blob_dir.join(&blob_id);
          let wire_bytes = byte_count.div_ceil(3).saturating_mul(4);
          if byte_count > crate::utils::model_image::MAX_OUTPUT_BYTES {
            omitted.get_or_insert("single image exceeds size limit");
          }
          let image = if omitted.is_some() || wire_bytes > remaining {
            None
          } else {
            remaining -= wire_bytes;
            if matches!(projection, ImageProjection::SendSuffix(start) if index < start) {
              Some(ContentBlock::Image { mime_type, data_base64: String::new() })
            } else if projection != ImageProjection::Inspect {
              let bytes = crate::utils::bounded_file::read(&path, byte_count)
                .await
                .map_err(|error| Error::Build(format!("read stored image: {error}")))?;
              Some(
                crate::utils::blocking::cpu(move || {
                  if bytes.len() != byte_count || blobs::blob_id(&bytes) != blob_id {
                    return Err(Error::Build("stored image integrity mismatch".into()));
                  }
                  let mime = crate::utils::image_format::supported_mime(&bytes)
                    .ok_or_else(|| Error::Build("invalid stored image format".into()))?;
                  Ok(ContentBlock::Image {
                    mime_type: mime.into(),
                    data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                  })
                })
                .await
                .map_err(|e| Error::Build(e.to_string()))??,
              )
            } else {
              Some(ContentBlock::ImageRef { blob_id, byte_count, mime_type, dimensions })
            }
          };
          (path, image)
        }
        ContentBlock::Image { data_base64, .. } => {
          if data_base64.len() > crate::utils::model_image::MAX_SOURCE_BYTES.div_ceil(3) * 4 {
            return Err(Error::Build("stored image exceeds 100 MiB".into()));
          }
          let (bytes, id, image, length) = crate::utils::model_image::process(move || {
            let bytes = base64::engine::general_purpose::STANDARD
              .decode(data_base64)
              .map_err(|e| e.to_string())?;
            let id = blobs::blob_id(&bytes);
            let mut image = None;
            let mut length = 0;
            if omitted.is_none() && remaining > 0 {
              let prepared = crate::utils::model_image::prepare(&bytes)?;
              let wire_bytes = prepared.bytes.len().div_ceil(3) * 4;
              if wire_bytes <= remaining {
                length = wire_bytes;
                image = Some(if projection != ImageProjection::Inspect {
                  ContentBlock::Image {
                    mime_type: prepared.mime.into(),
                    data_base64: base64::engine::general_purpose::STANDARD.encode(&prepared.bytes),
                  }
                } else {
                  ContentBlock::ImageRef {
                    mime_type: prepared.mime.into(),
                    blob_id: id.clone(),
                    byte_count: bytes.len(),
                    dimensions: Some(prepared.dimensions), // this reference names the original bytes
                  }
                });
              }
            }
            Ok((bytes, id, image, length))
          })
          .await
          .map_err(Error::Build)?;
          remaining -= length;
          let path = blob_dir.join(&id);
          if matches!(projection, ImageProjection::Send | ImageProjection::SendSuffix(_)) {
            let directory = blob_dir.to_path_buf();
            crate::utils::blocking::io(move || blobs::save_image_bytes(&directory, &bytes))
              .await
              .map_err(|e| Error::Build(e.to_string()))?
              .map_err(|e| Error::Build(e.to_string()))?;
          }
          (path, image)
        }
        other => {
          projected.push(other);
          continue;
        }
      };
      let reason = omitted.or_else(|| image.is_none().then_some("image budget exceeded"));
      deliveries.push(ImageDelivery {
        path,
        reason,
        from_view_image,
        source_path: source_path.clone(),
      });
      // Blocks are assembled backwards, then restored to their original order below.
      if let Some(image) = image {
        images = true;
        projected.push(image);
      }
    }
    projected.reverse();
    *content = projected;
  }
  Ok((images, deliveries))
}

/// An admission decision, not generated prompt text. Its durable event owns any explanation.
pub struct ImageDelivery {
  pub path: PathBuf,
  pub reason: Option<&'static str>,
  pub from_view_image: bool,
  pub source_path: Option<String>,
}

/// Save image input and its path notice together, before it enters session history.
/// Repeated admission (input endpoint -> session queue) is idempotent.
pub async fn retain_input(blob_dir: &Path, message: &mut Message) -> Result<(), Error> {
  if matches!(message, Message::User { metadata, .. } if metadata["tool_name"] == "view_image") {
    return Ok(());
  }
  let content = match message {
    Message::User { content, .. }
    | Message::Assistant { content, .. }
    | Message::System { content, .. }
    | Message::Developer { content, .. } => content,
    _ => return Ok(()),
  };
  let mut retained = Vec::new();
  for block in std::mem::take(content) {
    let block = if let ContentBlock::Image { data_base64, .. } = block {
      if data_base64.len() > crate::utils::model_image::MAX_SOURCE_BYTES.div_ceil(3) * 4 {
        return Err(Error::Build("image exceeds 100 MiB".into()));
      }
      let prepared = crate::utils::model_image::process(move || {
        let bytes = base64::engine::general_purpose::STANDARD
          .decode(data_base64)
          .map_err(|e| e.to_string())?;
        crate::utils::model_image::prepare(&bytes)
      })
      .await
      .map_err(Error::Build)?;
      let directory = blob_dir.to_path_buf();
      crate::utils::blocking::io(move || {
        blobs::save_image_bytes(&directory, &prepared.bytes)
          .map_err(|e| Error::Build(e.to_string()))?;
        Ok::<_, Error>(ContentBlock::ImageRef {
          mime_type: prepared.mime.into(),
          blob_id: blobs::blob_id(&prepared.bytes),
          byte_count: prepared.bytes.len(),
          dimensions: Some(prepared.output_dimensions),
        })
      })
      .await
      .map_err(|e| Error::Build(e.to_string()))??
    } else {
      block
    };
    if let ContentBlock::ImageRef { blob_id, .. } = &block {
      if !blobs::is_blob_id(blob_id) {
        return Err(Error::Build("invalid stored image reference".into()));
      }
      let directory = blob_dir.to_path_buf();
      let id = blob_id.clone();
      let alias =
        super::error::blocking(move || super::env_aliases::Aliases::open(&directory)?.blob(&id))
          .await
          .map_err(|e| Error::Build(e.to_string()))?;
      let text = format!("Image read and stored at \"$WISH_BLOB_ROOT/{alias}\".");
      if !matches!(retained.last(), Some(ContentBlock::Text { text: previous }) if previous == &text)
      {
        retained.push(ContentBlock::Text { text });
      }
    }
    retained.push(block);
  }
  *content = retained;
  Ok(())
}

/// Images remain inspectable by blob reference without duplicating base64 in the JSON response.
pub(super) fn project_message_image_references(message: &mut Value) {
  for role in ["System", "Developer", "User", "Assistant"] {
    let Some(blocks) = message
      .get_mut(role)
      .and_then(|message| message.get_mut("content"))
      .and_then(Value::as_array_mut)
    else {
      continue;
    };
    for block in blocks {
      if let Some(image) = block.get("ImageRef") {
        let mut projected = serde_json::json!({"Image": {
          "mime_type": image["mime_type"], "image_blob_id": image["blob_id"],
          "byte_count": image["byte_count"], "data_base64": "[image bytes represented by blob reference]"
        }});
        if let Some(size) = image.get("dimensions") {
          projected["Image"]["dimensions"] = size.clone();
        }
        *block = projected;
        continue;
      }
      let Some(image) = block.get_mut("Image").and_then(Value::as_object_mut) else { continue };
      let Some(Value::String(encoded)) = image.remove("data_base64") else { continue };
      if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&encoded) {
        image.insert("image_blob_id".into(), Value::String(blobs::blob_id(&bytes)));
        image.insert("byte_count".into(), serde_json::json!(bytes.len()));
      }
      image.insert(
        "data_base64".into(),
        Value::String("[image bytes represented by blob reference]".into()),
      );
    }
  }
}
