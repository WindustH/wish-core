//! The conversation, as the model sees it.
//!
//! A `Conversation` is a flat list of messages, oldest first; folding it into the turn structure a
//! wire demands is the model call's job. `Reasoning` is the variant to get right: `plaintext` is the
//! readable text that has to go back, `signature` proves it, `ciphertext` is a payload that stands
//! in for it, and `display` is the one field meant for a reader - it never goes back upstream.

use serde_json::Value;

/// Marks the request-local user instruction following an output-limited assistant segment.
pub const OUTPUT_CONTINUATION_SOURCE: &str = "wish_request_continuation";

/// The conversation in order, oldest message first.
pub type Conversation = Vec<Message>;

/// One piece of content inside a message.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub enum ContentBlock {
  /// Plain text.
  Text { text: String },
  /// Immutable session-local image derivative; resolved before protocol rendering.
  ImageRef {
    mime_type: String,
    blob_id: String,
    byte_count: usize,
    /// Presentation size of the stored bytes, after normalization. Never rendered upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dimensions: Option<(u32, u32)>,
  },
  /// Immutable prepared native input. Never resolve the original path during replay.
  MediaRef {
    blob_id: String,
    byte_count: usize,
    mime_type: String,
    provider: String,
    units: u32, // pages for PDF, ceiling seconds for audio/video
    label: String,
  },
  /// Ephemeral request data. Never stored as part of a durable entry.
  #[serde(skip)]
  Media { mime_type: String, data_base64: String },
  /// An inline image, base64 encoded, with the media type it was encoded from.
  Image { mime_type: String, data_base64: String },
}

/// Format of provider-specific reasoning material. Never infer compatibility from the field name.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningOpaqueKind {
  OpenAiEncrypted,
  AnthropicSignature,
  AnthropicRedacted,
  GoogleSignature,
  GoogleInteractionsThought,
  BedrockSignature,
  BedrockRedacted,
}

/// One message in the conversation, independent of any wire's role names.
///
/// Every variant carries application-owned `metadata`: any JSON value, defaulting to null.
/// It is preserved by serialization and session storage, but never sent upstream.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub enum Message {
  /// Instructions that outrank the conversation, on wires that have a place for them.
  System {
    /// Application-owned data; never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    metadata: Value,
    content: Vec<ContentBlock>,
  },
  /// Instructions from the integrating application: a role most wires fold into `System` or `User`.
  Developer {
    /// Application-owned data; never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    metadata: Value,
    /// Only an explicitly pinned leading Developer instruction survives every compaction.
    /// Missing on stored records from before this field existed means legacy pinned behavior;
    /// new HTTP input normalizes an omitted value to `Some(false)` before storing it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixed: Option<bool>,
    content: Vec<ContentBlock>,
  },
  /// A message from the caller.
  User {
    /// Application-owned data; never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    metadata: Value,
    content: Vec<ContentBlock>,
  },
  /// A message the model produced.
  Assistant {
    /// OpenAI Responses message phase, replayed verbatim on that wire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
    /// Application-owned data; never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    metadata: Value,
    content: Vec<ContentBlock>,
  },
  /// Thinking the model produced, which the service expects to see again on the next turn.
  Reasoning {
    /// Application-owned data; never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    metadata: Value,

    /// A provider item that must be replayed verbatim. Google Interactions uses this for thought
    /// steps whose signed summary can contain several text or image parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replay_item: Option<Value>,
    /// Missing on old persisted records: unknown opaque material must not be replayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opaque_kind: Option<ReasoningOpaqueKind>,

    /// The model that produced this reasoning. Sessions recover this from the originating
    /// call for older entries. Local provenance only; never part of an upstream message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_model: Option<String>,

    /// The readable thinking text the wire gave and gets back: `thinking`, `reasoningText.text`,
    /// `reasoning_content`, `reasoning_text` content, a thought part.
    plaintext: String,
    /// The thinking text meant for a reader when distinct from `plaintext` (e.g. a provider's own
    /// summary). Omitted when identical to `plaintext` so full thinking text is stored only once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display: Option<String>,
    /// The proof that rides with `plaintext` (`signature`, `thoughtSignature`); only replayed when
    /// `opaque_kind` matches the target wire. Empty when the wire returned none.
    signature: String,
    /// A payload that stands in for `plaintext` rather than proving it: a redacted block's blob, an
    /// encrypted reasoning item. Filled means the block is redacted or encrypted; `opaque_kind`
    /// identifies its format; incompatible renderers ignore this payload.
    ciphertext: String,
  },
  /// One tool call the model asked for; `arguments` is the JSON object it was called with.
  ToolUse {
    /// Application-owned data; never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    metadata: Value,
    call_id: String,
    name: String,
    arguments: Value,
  },
  /// The result of one tool call, paired by `call_id`; `content` travels as JSON when it is an
  /// object and is stringified otherwise.
  ToolResult {
    /// Application-owned data; never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    metadata: Value,
    call_id: String,
    name: String,
    content: Value,
  },
  /// A compacted history standing in for the messages it replaced: the service produced it, the
  /// payload is opaque, and it goes back exactly as it came, ahead of whatever follows it.
  ///
  /// Only the responses wire carries one; every other wire refuses the conversation rather than
  /// quietly sending the rest of it, which would look like a history that never happened.
  UpstreamCompaction {
    /// Application-owned data; never sent to the model.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    metadata: Value,

    /// The service's name for this compaction, when it gave one.
    id: Option<String>,
    /// The encrypted history, sent back verbatim.
    encrypted_content: String,
  },
}

impl ReasoningOpaqueKind {
  /// `material` when the message says it is of the `expected` format, and nothing otherwise.
  ///
  /// Opaque material only means something to the wire that produced it, and old persisted reasoning
  /// has no provenance at all: such a message keeps its readable text, never its opaque payloads.
  pub(crate) fn material_if_kind(kind: Option<Self>, expected: Self, material: &str) -> &str {
    if kind == Some(expected) { material } else { "" }
  }
}

/// An inline image as the data URL the OpenAI-style wires take it in.
pub(crate) fn image_data_url(mime_type: &str, data_base64: &str) -> String {
  format!("data:{mime_type};base64,{data_base64}")
}

impl Message {
  /// Only persist `display` when it differs from `plaintext`.
  pub(crate) fn normalized_reasoning_display(plaintext: &str, display: String) -> Option<String> {
    (display != plaintext).then_some(display)
  }

  /// Effective reader-facing thinking text: explicit `display` when present, otherwise `plaintext`.
  pub fn reasoning_display<'a>(plaintext: &'a str, display: &'a Option<String>) -> &'a str {
    display.as_deref().unwrap_or(plaintext)
  }

  /// Readable reasoning that carries no proof: the text is both what goes back and what a reader
  /// is shown.
  pub(crate) fn reasoning_text(text: String) -> Self {
    Self::Reasoning {
      metadata: Value::Null,
      replay_item: None,
      opaque_kind: None,
      source_model: None,
      display: None,
      plaintext: text,
      signature: String::new(),
      ciphertext: String::new(),
    }
  }

  /// Reasoning text with the proof the wire sealed it with. `kind` names the proof's format, and is
  /// only recorded when there is a proof to name: an empty `signature` leaves plain text.
  pub(crate) fn signed_reasoning(
    text: String,
    signature: String,
    kind: ReasoningOpaqueKind,
  ) -> Self {
    Self::Reasoning {
      metadata: Value::Null,
      replay_item: None,
      opaque_kind: (!signature.is_empty()).then_some(kind),
      source_model: None,
      display: None,
      plaintext: text,
      signature,
      ciphertext: String::new(),
    }
  }

  /// Reasoning the wire handed back only as a payload that stands in for the text, of the `kind`
  /// format: a redacted block, an encrypted item.
  pub(crate) fn redacted_reasoning(ciphertext: String, kind: ReasoningOpaqueKind) -> Self {
    Self::Reasoning {
      metadata: Value::Null,
      replay_item: None,
      opaque_kind: Some(kind),
      source_model: None,
      plaintext: String::new(),
      display: None,
      signature: String::new(),
      ciphertext,
    }
  }

  /// The fixed prefix stops at the first non-System or unpinned Developer message.
  pub fn is_fixed_instruction(&self) -> bool {
    match self {
      Self::System { .. } => true,
      Self::Developer { fixed, .. } => fixed.unwrap_or(true),
      _ => false,
    }
  }

  /// API callers must opt in to pinning; only old persisted messages use the legacy default.
  pub fn normalize_new_input(&mut self) {
    if let Self::Developer { fixed, .. } = self {
      fixed.get_or_insert(false);
    }
  }

  /// Read application-owned metadata, independently of the message variant.
  pub fn get_metadata(&self) -> &Value {
    match self {
      Self::System { metadata, .. }
      | Self::Developer { metadata, .. }
      | Self::User { metadata, .. }
      | Self::Assistant { metadata, .. }
      | Self::Reasoning { metadata, .. }
      | Self::ToolUse { metadata, .. }
      | Self::ToolResult { metadata, .. }
      | Self::UpstreamCompaction { metadata, .. } => metadata,
    }
  }

  /// Replace application-owned metadata with any JSON value. Null clears it.
  pub fn set_metadata(&mut self, value: Value) {
    let metadata = match self {
      Self::System { metadata, .. }
      | Self::Developer { metadata, .. }
      | Self::User { metadata, .. }
      | Self::Assistant { metadata, .. }
      | Self::Reasoning { metadata, .. }
      | Self::ToolUse { metadata, .. }
      | Self::ToolResult { metadata, .. }
      | Self::UpstreamCompaction { metadata, .. } => metadata,
    };
    *metadata = value;
  }
}
