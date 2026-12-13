//! Google `generateContent` response wire.
//!
//! Conversions:
//! - The reply is read from `candidates[0].content.parts`, in order.
//! - A `thought: true` part becomes `Reasoning` with its text in `plaintext` / `display` and the
//!   `thoughtSignature` in `signature`. A signature sitting on a `functionCall` or text part becomes
//!   a signature-only `Reasoning` emitted just before it, so the request side can attach it back to
//!   the part it came from.
//! - `functionCall` becomes `ToolUse` (`name` required, `id` optional), text parts accumulate into
//!   `Assistant`, and `inlineData` becomes `Image`.
//! - `finishReason` maps `STOP` to `Stop` unless a call was made (`ToolUse`), `MAX_TOKENS` to
//!   `MaxOutputLengthExceeded`, the safety family (`SAFETY`, `RECITATION`, `BLOCKLIST`,
//!   `PROHIBITED_CONTENT`, `SPII`, `IMAGE_SAFETY`) to `ContentFilter` and
//!   `MALFORMED_FUNCTION_CALL` to `MalformedToolUse`.
//!
//! Trade-offs:
//! - Candidates past the first are dropped: a reply carrying several keeps only `candidates[0]`.
//! - `promptFeedback.blockReason` (a prompt blocked before generation) is not modeled yet, and the
//!   wire's error envelope maps to `Error::Upstream` with `error.status` as the code.

use crate::protocol::error::Error;
use crate::protocol::http_error::decode_in_band;
use crate::protocol::model_use::response::fold_thoughts_into_output;
use crate::protocol::{ContentBlock, Message, ReasoningOpaqueKind, Response, StopReason, Usage};
use serde_json::{Value, json};

pub fn decode(body: &Value) -> Result<Response, Error> {
  if body.get("error").is_some() {
    return Err(decode_in_band_error(body));
  }

  let mut messages: Vec<Message> = Vec::new();
  let mut content: Vec<ContentBlock> = Vec::new();
  let flush = |messages: &mut Vec<Message>, content: &mut Vec<ContentBlock>| {
    if content.is_empty() {
      return;
    }
    messages.push(Message::Assistant {
      phase: None,
      metadata: Default::default(),
      content: std::mem::take(content),
    });
  };
  // A signature that arrives on its own (a bare `thoughtSignature` part, or a `thought` part
  // without text) belongs to the reasoning it concludes: fill the previous reasoning message
  // when it carries no signature yet, otherwise become its own signature-only reasoning so the
  // replay rule (§4.2) never drops it.
  let land_signature =
    |messages: &mut Vec<Message>, content: &mut Vec<ContentBlock>, proof: &str| {
      if proof.is_empty() {
        return;
      }
      match messages.last_mut() {
        Some(Message::Reasoning { signature, opaque_kind, .. }) if signature.is_empty() => {
          *signature = proof.to_owned();
          *opaque_kind = Some(ReasoningOpaqueKind::GoogleSignature);
        }
        _ => {
          flush(messages, content);
          messages.push(build_signature_only(proof));
        }
      }
    };
  if let Some(parts) = body.pointer("/candidates/0/content/parts").and_then(Value::as_array) {
    for part in parts {
      let signature = part.get("thoughtSignature").and_then(Value::as_str).unwrap_or("");
      if part.get("thought") == Some(&Value::Bool(true)) {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
          flush(&mut messages, &mut content);
          messages.push(Message::signed_reasoning(
            text.to_owned(),
            signature.to_owned(),
            ReasoningOpaqueKind::GoogleSignature,
          ));
          continue;
        }
        land_signature(&mut messages, &mut content, signature);
        continue;
      }
      if let Some(function_call) = part.get("functionCall") {
        flush(&mut messages, &mut content);
        if !signature.is_empty() {
          messages.push(build_signature_only(signature));
        }
        messages.push(decode_function_call(function_call)?);
        continue;
      }
      if let Some(text) = part.get("text").and_then(Value::as_str) {
        if !signature.is_empty() {
          flush(&mut messages, &mut content);
          messages.push(build_signature_only(signature));
        }
        content.push(ContentBlock::Text { text: text.to_owned() });
        continue;
      }
      if let Some(inline_data) = part.get("inlineData") {
        content.push(ContentBlock::Image {
          mime_type: inline_data.get("mimeType").and_then(Value::as_str).unwrap_or("").to_owned(),
          data_base64: inline_data.get("data").and_then(Value::as_str).unwrap_or("").to_owned(),
        });
        continue;
      }
      // A part that carries nothing but a signature still lands; everything else is tolerated.
      land_signature(&mut messages, &mut content, signature);
    }
  }
  flush(&mut messages, &mut content);

  let has_tool_uses = messages.iter().any(|message| matches!(message, Message::ToolUse { .. }));
  Ok(Response {
    messages,
    stop_reason: decode_stop_reason(body, has_tool_uses),
    usage: decode_usage(body),
    account_state: None,
  })
}

/// A signature-only reasoning message: the proof of the part that follows it, without text of its
/// own.
fn build_signature_only(proof: &str) -> Message {
  Message::signed_reasoning(String::new(), proof.to_owned(), ReasoningOpaqueKind::GoogleSignature)
}

/// The failure an `error` object in a body or a stream chunk reports.
pub(crate) fn decode_in_band_error(body: &Value) -> Error {
  let error =
    decode_in_band(body.get("error"), &["status"], "upstream reported an error without a message");
  if body.pointer("/error/status").and_then(Value::as_str) == Some("RESOURCE_EXHAUSTED") {
    error.with_retry_after(crate::protocol::http_error::google_reset_ms(body))
  } else {
    error
  }
}

/// GenerateContent may pair by position only. The durable tool batch still requires
/// unique nonempty IDs, including for parallel calls with the same function name.
pub(crate) fn local_call_id(call: &Value) -> String {
  call["id"]
    .as_str()
    .filter(|id| !id.is_empty())
    .map(str::to_owned)
    .unwrap_or_else(|| format!("wish-local-google-{}", uuid::Uuid::new_v4()))
}

fn decode_function_call(function_call: &Value) -> Result<Message, Error> {
  let name = function_call
    .get("name")
    .and_then(Value::as_str)
    .ok_or_else(|| Error::Malformed("functionCall part is missing `name`".to_owned()))?;
  let call_id = local_call_id(function_call);
  let arguments = function_call.get("args").cloned().unwrap_or_else(|| json!({}));
  Ok(Message::ToolUse { metadata: Default::default(), call_id, name: name.to_owned(), arguments })
}

fn decode_stop_reason(body: &Value, has_tool_uses: bool) -> StopReason {
  map_stop_reason(body.pointer("/candidates/0/finishReason").and_then(Value::as_str), has_tool_uses)
}

pub(crate) fn map_stop_reason(finish: Option<&str>, has_tool_uses: bool) -> StopReason {
  match finish {
    Some("STOP") if has_tool_uses => StopReason::ToolUse,
    Some("STOP") => StopReason::Stop,
    None if has_tool_uses => StopReason::ToolUse,
    Some("MAX_TOKENS") => StopReason::MaxOutputLengthExceeded,
    Some("MALFORMED_FUNCTION_CALL") => StopReason::MalformedToolUse,
    Some(
      "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY",
    ) => StopReason::ContentFilter,
    _ => StopReason::Unknown,
  }
}

/// Maps the top-level `usageMetadata`. The wire reports thinking tokens separately in
/// `thoughtsTokenCount` while billing them as output; `output_tokens` folds them in so the
/// number is what the model was charged, matching the dialects whose completion count already
/// includes reasoning.
pub(crate) fn decode_usage(body: &Value) -> Usage {
  let usage = body.get("usageMetadata");
  let field =
    |key: &str| -> Option<u64> { usage.and_then(|usage| usage.get(key)).and_then(Value::as_u64) };
  let candidates = field("candidatesTokenCount");
  let thoughts = field("thoughtsTokenCount");
  Usage {
    input_tokens: field("promptTokenCount"),
    cached_input_tokens: field("cachedContentTokenCount"),
    cache_write_input_tokens: None,
    output_tokens: fold_thoughts_into_output(candidates, thoughts),
    reasoning_tokens: thoughts,
    total_tokens: field("totalTokenCount"),
  }
}
