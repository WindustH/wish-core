//! Google `interactions` request wire (`POST /v1beta/interactions`).
//!
//! Conversions:
//! - `model` travels in the body, since the URL carries no model segment.
//! - The leading run of `System` and `Developer` messages becomes the top-level
//!   `system_instruction` string, its text blocks joined with newlines. A `System` or `Developer`
//!   message past the leading run becomes a `user_input` step in place.
//! - The rest of the conversation becomes the `input[]` array of steps: `user_input`,
//!   `model_output`, `function_call`, `function_result` and `thought`. Images are flat blocks
//!   (`{"type": "image", "mime_type", "data"}`).
//! - `Reasoning` replays a typed original `thought` step, preserving signed multipart summaries;
//!   unsigned plaintext may become an unsigned thought, but unknown/foreign proofs are not reused.
//!
//! Constraints:
//! - Model-generated steps must be resent exactly as received: stripping or editing a `thought` step
//!   or its signature corrupts the reasoning context, and stateless mode has to resend the built-in
//!   tools' signatures too. A signature belongs only to the step that carried it - never to a
//!   `user_input`, a `model_output` or a custom `function_call`.
//! - Instructions go in the top-level `system_instruction`, which only takes text: a non-text block
//!   in the leading instruction run is rejected. A `function_result` answers the `function_call`
//!   before it.
//!
//! Trade-offs:
//! - The wire has no developer role: past the leading run a `Developer` message is sent as user
//!   input, so application instructions travel with the user's own words.
//! - `tool_choice`, `max_output_tokens` and `ReasoningConfig` share `generation_config`, which is
//!   omitted when all of them are absent; `stream` is always sent, since one body serves both calls.
//! - Of the reasoning axes only a tier word and a summary have a spelling (`thinking_level`, spelled
//!   lowercase, and `thinking_summaries`); an off switch is rejected.
//! - The full renderer emits a stateless request. The optional continuation adapter adds storage and
//!   replaces the retained input prefix with a previous interaction ID.
//! - A call goes out as `name` + `arguments`; the decoders also read `tool_name` + `args`, which
//!   older traffic spells.
//! - Not modeled: the eight built-in tools (and the signatures their steps carry), `agent` /
//!   `agent_config`, `background`, `response_format`, `seed`,
//!   `stop_sequences`, `speech_config`, `transcription_config`, `video_config`, and the retrieve /
//!   cancel / delete endpoints.
//! - Tool results pass the payload through unchanged, and call/result pairing is not validated yet.
//! - Caching is implicit here, so `PromptCache` is not sent: explicit cached content is not
//!   modeled.

use crate::protocol::error::Error;
use crate::protocol::model_use::request::split_turn_instructions;
use crate::protocol::{
  ContentBlock, Message, ReasoningConfig, ReasoningOpaqueKind, ReasoningSummary, Request, Tool,
  ToolChoice,
};
use serde_json::{Map, Value, json};

/// Headers every call carries, besides auth and `content-type`.
pub const HEADERS: &[(&str, &str)] = &[];

pub fn render(request: &Request) -> Result<Value, Error> {
  let mut body = Map::new();
  body.insert("model".into(), json!(request.model));
  body.insert("stream".into(), json!(request.stream));
  // The wire takes the leading instruction run at the top level; an instruction past it becomes
  // user input inside `render_steps`.
  let (instruction, rest) = split_turn_instructions(
    &request.conversation,
    "instruction can only carry text blocks on the interactions wire",
  )?;
  body.insert("input".into(), Value::Array(render_steps(&rest)?));
  let instruction: Vec<&str> = instruction.into_iter().flatten().collect();
  if !instruction.is_empty() {
    body.insert("system_instruction".into(), json!(instruction.join("\n")));
  }
  if !request.tools.is_empty() {
    let tools: Vec<Value> = request.tools.iter().map(render_tool).collect();
    body.insert("tools".into(), Value::Array(tools));
  }
  if let Some(config) = render_generation_config(request)? {
    body.insert("generation_config".into(), config);
  }
  body.insert("store".into(), json!(false));
  Ok(Value::Object(body))
}

pub fn render_steps(conversation: &[Message]) -> Result<Vec<Value>, Error> {
  let mut steps: Vec<Value> = Vec::new();
  for message in conversation {
    match message {
      Message::UpstreamCompaction { .. } => {
        return Err(Error::Build(
          "the interactions wire cannot carry a compacted conversation".to_owned(),
        ));
      }
      // Past the leading run, system and developer instructions are the same `user_input` step as
      // the user's own words on this wire.
      Message::System { content, .. }
      | Message::Developer { content, .. }
      | Message::User { content, .. } => {
        steps.push(json!({"type": "user_input", "content": render_content_blocks(content)?}))
      }
      Message::Reasoning { replay_item, plaintext, opaque_kind, .. } => {
        let replay_item = if *opaque_kind == Some(ReasoningOpaqueKind::GoogleInteractionsThought) {
          replay_item.as_ref()
        } else {
          None
        };
        let step = match replay_item
          .filter(|item| item.get("type").and_then(Value::as_str) == Some("thought"))
        {
          Some(item) => Some(item.clone()),
          None if opaque_kind.is_none() => render_unsigned_thought(plaintext),
          // A signed foreign thought cannot be treated as a Google Interactions proof.
          None => None,
        };
        if let Some(step) = step {
          steps.push(step);
        }
      }
      Message::Assistant { content, .. } => {
        if !content.is_empty() {
          steps.push(render_model_output(content)?);
        }
      }
      Message::ToolUse { call_id, name, arguments, .. } => {
        let mut step = json!({"type": "function_call", "name": name, "arguments": arguments});
        if !call_id.is_empty() {
          step["id"] = json!(call_id);
        }
        steps.push(step);
      }
      Message::ToolResult { call_id, name, content, .. } => {
        let mut step = json!({"type": "function_result", "name": name, "result": crate::protocol::model_use::tool::tool_result_value(content)});
        if !call_id.is_empty() {
          step["call_id"] = json!(call_id);
        }
        steps.push(step);
      }
    }
  }
  Ok(steps)
}

fn render_model_output(content: &[ContentBlock]) -> Result<Value, Error> {
  if content.iter().any(|block| {
    matches!(
      block,
      ContentBlock::Image { .. }
        | ContentBlock::ImageRef { .. }
        | ContentBlock::Media { .. }
        | ContentBlock::MediaRef { .. }
    )
  }) {
    return Err(Error::Build(
      "model_output cannot carry images on the interactions wire".to_owned(),
    ));
  }
  Ok(json!({"type": "model_output", "content": render_content_blocks(content)?}))
}

fn render_content_blocks(content: &[ContentBlock]) -> Result<Vec<Value>, Error> {
  let mut blocks: Vec<Value> = Vec::new();
  for block in content {
    match block {
      ContentBlock::Text { text } => blocks.push(json!({"type": "text", "text": text})),
      ContentBlock::ImageRef { .. } | ContentBlock::MediaRef { .. } => {
        return Err(Error::Build("unresolved media reference".into()));
      }
      ContentBlock::Media { mime_type, data_base64 } => {
        blocks.push(json!({"type": if mime_type=="application/pdf" {"document"} else if mime_type.starts_with("audio/") {"audio"} else {"video"}, "mime_type":mime_type,"data":data_base64}));
      }
      ContentBlock::Image { mime_type, data_base64 } => {
        blocks.push(json!({"type": "image", "mime_type": mime_type, "data": data_base64}))
      }
    }
  }
  Ok(blocks)
}

/// A thought step carrying readable text and no proof, or nothing when there is no text to carry.
fn render_unsigned_thought(plaintext: &str) -> Option<Value> {
  if plaintext.is_empty() {
    return None;
  }
  Some(json!({"type": "thought", "summary": [{"type": "text", "text": plaintext}]}))
}

fn render_tool(tool: &Tool) -> Value {
  json!({
    "type": "function",
    "name": tool.name,
    "description": tool.description,
    "parameters": tool.input_schema,
  })
}

fn render_generation_config(request: &Request) -> Result<Option<Value>, Error> {
  let mut config = Map::new();
  if !request.tools.is_empty()
    && let Some(choice) = request.tool_choice
  {
    let choice = match choice {
      ToolChoice::Auto => "auto",
      ToolChoice::None => "none",
      ToolChoice::Required => "any",
    };
    config.insert("tool_choice".into(), json!(choice));
  }
  if let Some(max_output_tokens) = request.max_output_tokens {
    config.insert("max_output_tokens".into(), json!(max_output_tokens));
  }
  if let Some(reasoning) = &request.reasoning {
    render_reasoning(reasoning, &mut config)?;
  }
  if config.is_empty() {
    return Ok(None);
  }
  Ok(Some(Value::Object(config)))
}

/// Of the reasoning axes this wire spells a tier word and a summary only: `enabled: false` has no
/// spelling.
fn render_reasoning(
  config: &ReasoningConfig,
  output: &mut Map<String, Value>,
) -> Result<(), Error> {
  if config.enabled == Some(false) {
    return Err(Error::Build("the interactions wire has no reasoning off switch".to_owned()));
  }
  if let Some(effort) = &config.effort {
    output.insert("thinking_level".into(), json!(effort.to_lowercase()));
  }
  match config.summary {
    Some(ReasoningSummary::Auto) => {
      output.insert("thinking_summaries".into(), json!("auto"));
    }
    Some(ReasoningSummary::None) => {
      output.insert("thinking_summaries".into(), json!("none"));
    }
    None => {}
  }
  Ok(())
}
