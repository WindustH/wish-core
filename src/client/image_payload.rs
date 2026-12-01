//! Keep image strings out of the intermediate provider JSON tree. Only explicit,
//! unpredictable per-call bindings are expanded, directly into the final byte buffer.
use crate::protocol::{ContentBlock, Message, Request, error::Error};
use serde_json::Value;
use std::{borrow::Cow, io::Write};

struct ImageBinding<'a> {
  token: String,
  mime: &'a str,
  data_base64: &'a str,
}
pub(super) struct Images<'a>(Vec<ImageBinding<'a>>);
impl<'a> Images<'a> {
  pub fn bind(request: &'a Request) -> Result<(Cow<'a, Request>, Self), Error> {
    let (conversation, images) = Self::bind_conversation(&request.conversation)?;
    if images.0.is_empty() {
      return Ok((Cow::Borrowed(request), images));
    }
    let projected = Request {
      stream: request.stream,
      model: request.model.clone(),
      conversation: conversation.into_owned(),
      tools: request.tools.clone(),
      tool_choice: request.tool_choice,
      max_output_tokens: request.max_output_tokens,
      reasoning: request.reasoning.clone(),
      cache: request.cache.clone(),
    };
    Ok((Cow::Owned(projected), images))
  }
  pub fn bind_conversation(messages: &'a [Message]) -> Result<(Cow<'a, [Message]>, Self), Error> {
    let has_images = messages.iter().any(|message| match message {
      Message::User { content, .. }
      | Message::Assistant { content, .. }
      | Message::System { content, .. }
      | Message::Developer { content, .. } => {
        content.iter().any(|block| matches!(block, ContentBlock::Image { .. }))
      }
      _ => false,
    });
    if !has_images {
      return Ok((Cow::Borrowed(messages), Self(Vec::new())));
    }
    let mut images = Vec::new();
    let mut total = 0usize;
    let mut content = |blocks: &'a [ContentBlock]| -> Result<Vec<ContentBlock>, Error> {
      blocks
        .iter()
        .map(|block| {
          if let ContentBlock::Image { mime_type, data_base64 } = block {
            total = total.saturating_add(data_base64.len());
            if total > crate::utils::model_image::MAX_WIRE_BYTES {
              return Err(Error::Build(
                "model image payload exceeds 24 MiB of Base64; use fewer images or crop them"
                  .into(),
              ));
            }
            let token = format!("wish-image-{}", uuid::Uuid::new_v4());
            images.push(ImageBinding { token: token.clone(), data_base64, mime: mime_type });
            Ok(ContentBlock::Image { mime_type: mime_type.clone(), data_base64: token })
          } else {
            Ok(block.clone())
          }
        })
        .collect()
    };
    let projected = messages
      .iter()
      .map(|message| {
        Ok(match message {
          Message::User { content: blocks, metadata } => {
            Message::User { content: content(blocks)?, metadata: metadata.clone() }
          }
          Message::Assistant { content: blocks, phase, metadata } => Message::Assistant {
            content: content(blocks)?,
            phase: phase.clone(),
            metadata: metadata.clone(),
          },
          Message::System { content: blocks, metadata } => {
            Message::System { content: content(blocks)?, metadata: metadata.clone() }
          }
          Message::Developer { content: blocks, metadata, fixed } => Message::Developer {
            content: content(blocks)?,
            metadata: metadata.clone(),
            fixed: *fixed,
          },
          other => other.clone(),
        })
      })
      .collect::<Result<Vec<_>, Error>>()?;
    Ok((Cow::Owned(projected), Self(images)))
  }
  pub fn bindings(&self) -> impl Iterator<Item = (&str, &str, &str)> {
    self.0.iter().map(|b| (b.token.as_str(), b.data_base64, b.mime))
  }
  pub fn serialize(&self, value: &Value) -> Result<Vec<u8>, Error> {
    self.serialize_measured(value).map(|(bytes, _)| bytes)
  }
  pub fn serialize_measured(&self, value: &Value) -> Result<(Vec<u8>, usize), Error> {
    if self.0.is_empty() {
      return serde_json::to_vec(value).map(|b| (b, 0)).map_err(|e| Error::Build(e.to_string()));
    }
    let mut output = Vec::new();
    let mut inline = 0;
    self.write(value, &mut output, &mut inline).map_err(|e| Error::Build(e.to_string()))?;
    Ok((output, inline))
  }
  pub fn digest(&self, value: &Value) -> Result<([u8; 32], usize), Error> {
    use sha2::{Digest, Sha256};
    struct HashWriter {
      hash: Sha256,
      len: usize,
    }
    impl Write for HashWriter {
      fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.hash.update(bytes);
        self.len += bytes.len();
        Ok(bytes.len())
      }
      fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
      }
    }
    let mut writer = HashWriter { hash: Sha256::new(), len: 0 };
    self.write(value, &mut writer, &mut 0).map_err(|e| Error::Build(e.to_string()))?;
    Ok((writer.hash.finalize().into(), writer.len))
  }
  fn write(&self, value: &Value, out: &mut impl Write, inline: &mut usize) -> std::io::Result<()> {
    match value {
      Value::String(text) => {
        for ImageBinding { token, data_base64: data, .. } in &self.0 {
          let prefix = if text == token {
            Some("")
          } else {
            text
              .strip_suffix(token.as_str())
              .filter(|prefix| prefix.starts_with("data:") && prefix.ends_with(";base64,"))
          };
          if let Some(prefix) = prefix {
            *inline += data.len();
            // Use JSON's string escaping for the MIME prefix and the encoded data too;
            // legacy input may contain invalid Base64 and must never inject raw JSON.
            out.write_all(b"\"")?;
            for segment in [prefix, *data] {
              if segment.bytes().all(|byte| byte >= 0x20 && byte != b'"' && byte != b'\\') {
                out.write_all(segment.as_bytes())?;
              } else {
                let encoded = serde_json::to_string(segment)?;
                out.write_all(&encoded.as_bytes()[1..encoded.len() - 1])?;
              }
            }
            out.write_all(b"\"")?;
            return Ok(());
          }
        }
        serde_json::to_writer(out, value)?;
      }
      Value::Array(values) => {
        out.write_all(b"[")?;
        for (index, value) in values.iter().enumerate() {
          if index > 0 {
            out.write_all(b",")?;
          }
          self.write(value, out, inline)?;
        }
        out.write_all(b"]")?;
      }
      Value::Object(values) => {
        out.write_all(b"{")?;
        for (index, (key, value)) in values.iter().enumerate() {
          if index > 0 {
            out.write_all(b",")?;
          }
          serde_json::to_writer(&mut *out, key)?;
          out.write_all(b":")?;
          self.write(value, out, inline)?;
        }
        out.write_all(b"}")?;
      }
      _ => serde_json::to_writer(out, value)?,
    }
    Ok(())
  }
}
