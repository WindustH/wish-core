//! Streamed calls: the events a protocol's decoder produces, and the accumulator that rebuilds a
//! response from them.
//!
//! A protocol decoder assembles nothing: it numbers blocks, opens them with their kind, streams
//! deltas into them and closes them. Numbering belongs to the protocol (chat completions number tool
//! calls, anthropic numbers content blocks, and a protocol without numbers of its own assigns them),
//! and the accumulator is the single place that turns those blocks back into our flat message list:
//! text blocks keep their boundaries inside one assistant message, a reasoning block becomes its own
//! message, a tool call becomes its own.
//!
//! The contract it enforces is the one a decoder is most likely to break: a block opens once, deltas
//! only land on the block they name, a tool block has an id and a name by the time it closes, and
//! nothing follows the terminal event. Violations are protocol errors, because from outside a stream
//! that breaks its own shape is indistinguishable from a malformed response body.
//!
//! The decoders live one module per protocol under this one, and [`StreamDecoder`] is the single
//! place that picks between them, so a client names its protocol once and never matches again. It
//! is also where a block ending becomes a completion: a block that closed on a normal record is
//! followed by [`StreamEvent::BlockComplete`], which an interrupted stream's partial output relies
//! on.
//!
//! Not every event is part of the answer: a stream may carry a reading beside it, such as the quota
//! a Codex account has left. That becomes [`StreamEvent::Account`] - the accumulator keeps the last
//! one it sees beside the messages, starting from the one
//! [`StreamAccumulator::with_account_state`] was handed for the reply head.

mod blocks;
mod partial;
#[allow(unused_imports)] // wish-test
pub use partial::PartialContent;
pub use partial::{
  IncompleteReason, PartialResponse, ReplayDisposition, StreamEnd, StreamFinalization,
  ToolExecutionState,
};

pub mod anthropic_messages;
pub mod bedrock_converse;
pub mod google_antigravity;
pub mod google_generate_content;
pub mod google_interactions;
pub mod mistral_conversations;
pub mod openai_chat;
pub mod openai_responses;

use std::collections::{BTreeMap, VecDeque};

use crate::protocol::account_state::AccountState;
use crate::protocol::error::Error;

use super::ReasoningReplay;
use super::message::{ContentBlock, Message};
use super::response::{Response, StopReason, Usage};
use super::tool::parse_tool_arguments;

/// Which protocol decodes a stream.
pub enum StreamDecoder {
  AnthropicMessages(anthropic_messages::Decoder),
  BedrockConverse(bedrock_converse::Decoder),
  GoogleGenerateContent(google_generate_content::Decoder),
  GoogleAntigravity(google_antigravity::Decoder),
  GoogleInteractions(google_interactions::Decoder),
  MistralConversations(mistral_conversations::Decoder),
  OpenAiChat(openai_chat::Decoder),
  OpenAiResponses(openai_responses::Decoder),
}

/// What [`StreamDecoder`] asks of each protocol's decoder.
trait WireDecoder {
  /// Decodes one record: its `event:` name, when the wire sends one, and its `data:` payload.
  fn feed(&mut self, event: Option<&str>, data: &str) -> Result<Vec<StreamEvent>, Error>;

  /// Synthesizes the terminal events of a body that ended without one. Only a wire whose body
  /// ending is its terminal has any; the others stay silent.
  fn finish(&mut self) -> Result<Vec<StreamEvent>, Error> {
    Ok(Vec::new())
  }

  /// Whether the block endings of the record just fed say their blocks are complete. A wire that
  /// can close an item whose own status says otherwise answers for that record here.
  fn confirms_block_ends(&self) -> bool {
    true
  }
}

impl StreamDecoder {
  pub fn checkpoint(&self) -> Option<Self> {
    match self {
      Self::GoogleGenerateContent(d) => Some(Self::GoogleGenerateContent(d.clone())),
      Self::GoogleAntigravity(d) => Some(Self::GoogleAntigravity(d.clone())),
      _ => None,
    }
  }

  fn get_wire_mut(&mut self) -> &mut dyn WireDecoder {
    match self {
      StreamDecoder::AnthropicMessages(decoder) => decoder,
      StreamDecoder::BedrockConverse(decoder) => decoder,
      StreamDecoder::GoogleGenerateContent(decoder) => decoder,
      StreamDecoder::GoogleAntigravity(decoder) => decoder,
      StreamDecoder::GoogleInteractions(decoder) => decoder,
      StreamDecoder::MistralConversations(decoder) => decoder,
      StreamDecoder::OpenAiChat(decoder) => decoder,
      StreamDecoder::OpenAiResponses(decoder) => decoder,
    }
  }

  /// Feeds one SSE record: its `event:` name (usually redundant with the payload's `type`) and its
  /// `data:` payload.
  pub fn feed(&mut self, event: Option<&str>, data: &str) -> Result<Vec<StreamEvent>, Error> {
    let wire = self.get_wire_mut();
    let events = wire.feed(event, data)?;
    // A block the wire closed without finishing it (a Responses item whose own status is
    // incomplete) must not be completed merely because the outer response is still open.
    if wire.confirms_block_ends() { Ok(append_block_completions(events)) } else { Ok(events) }
  }

  /// Synthesizes the terminal events of a body that ended without one. Only a protocol whose wire
  /// has no terminal marker (the body ending is the terminal) produces anything here; the others
  /// stay silent, and their accumulator then reports the missing stop event.
  pub fn finish(&mut self) -> Result<Vec<StreamEvent>, Error> {
    Ok(append_block_completions(self.get_wire_mut().finish()?))
  }
}

/// Follows every block ending of a normal record with the completion of that block.
///
/// Synthetic closing events on an abnormal terminal (a stop other than `Stop` or `ToolUse`) do not
/// complete their payloads; block endings delivered in earlier records keep their completions.
fn append_block_completions(events: Vec<StreamEvent>) -> Vec<StreamEvent> {
  let normal = !events.iter().any(|event| {
    matches!(event,
    StreamEvent::Stop(reason) if !matches!(reason, StopReason::Stop | StopReason::Continue | StopReason::ToolUse))
  });
  let mut out = Vec::with_capacity(events.len());
  for event in events {
    let index = match &event {
      StreamEvent::BlockEnd { index } if normal => Some(*index),
      _ => None,
    };
    out.push(event);
    if let Some(index) = index {
      out.push(StreamEvent::BlockComplete { index });
    }
  }
  out
}

/// What a streamed block carries.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockKind {
  Text,
  Reasoning,
  ToolUse,
}

/// One normalized event from a protocol's stream decoder.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub enum StreamEvent {
  /// Commit the current logical output; contains no provider credential.
  Checkpoint { revision: u64 },
  /// Discard only the speculative suffix of this logical model call.
  Rewind { revision: u64 },
  /// A cancellable native recovery attempt is about to start.
  Recovering { attempt: u32, delay_ms: u64 },
  /// Original prompt size, independent of additive continuation billing.
  InputTokens { tokens: u64 },
  /// A block opened at `index`; deltas for it may follow.
  BlockStart { index: u32, kind: BlockKind },
  /// Phase of a Responses assistant item. Its final snapshot may supply this after block end.
  AssistantPhase { index: u32, phase: String },
  /// Text appended to a text block.
  TextDelta { index: u32, delta: String },
  /// Replayable reasoning text appended to a reasoning block.
  ReasoningDelta { index: u32, delta: String },
  /// Display-only reasoning summary. Never contributes to replayable plaintext.
  ReasoningDisplayDelta { index: u32, delta: String },
  /// Reasoning signature (`signature`, `thoughtSignature`) appended as it arrives.
  ReasoningSignatureDelta { index: u32, signature: String },
  /// Reasoning ciphertext (`redacted_thinking.data`, `encrypted_content`, a redacted block) appended
  /// as it arrives.
  ReasoningCiphertextDelta { index: u32, ciphertext: String },
  /// A completed provider reasoning item whose multipart shape must survive stateless replay.
  ReasoningReplayItem { index: u32, item: serde_json::Value },
  /// Argument JSON fragment for a tool block. `call_id` and `name` arrive at least once before the
  /// block closes.
  ToolUseDelta { index: u32, call_id: Option<String>, name: Option<String>, arguments: String },
  /// The block is closed, possibly synthetically at an abnormal terminal.
  BlockEnd { index: u32 },
  /// The protocol confirms the closed block is complete. Never infer this from valid JSON alone.
  /// `StreamDecoder` supplies this after a real block ending or a successful terminal record.
  BlockComplete { index: u32 },
  /// Cumulative usage, replacing what was reported before.
  Usage(Usage),
  /// An account reading the stream itself carried, replacing whatever the reply head reported.
  Account(AccountState),
  /// An item the protocol handed over whole rather than streaming it in parts, at its own place in
  /// the index sequence: the opaque item a compacted history travels as.
  UpstreamCompaction { index: u32, id: Option<String>, encrypted_content: String },
  /// The response is over. Terminal.
  Stop(StopReason),
}

/// Rebuilds a [`Response`] from events, holding the stream to the contract above.
#[derive(Clone, Default)]
pub struct StreamAccumulator {
  checkpoint: Option<(u64, Box<StreamAccumulator>)>,
  /// How the protocol that produced the stream takes reasoning back; display-only without one.
  replay: ReasoningReplay,
  blocks: BTreeMap<u32, Block>,
  /// Whole items, at the index they were handed over at, beside the blocks.
  items: BTreeMap<u32, Message>,
  usage: Option<Usage>,
  stop_reason: Option<StopReason>,
  account_state: Option<AccountState>,
}

/// One block while it is being streamed.
#[derive(Clone)]
struct Block {
  kind: BlockKind,
  closed: bool,
  complete: bool,
  text: String,
  phase: Option<String>,
  plaintext: String,
  display: Option<String>,
  signature: String,
  ciphertext: String,
  replay_item: Option<serde_json::Value>,
  call_id: Option<String>,
  name: Option<String>,
  arguments: String,
}

impl Block {
  fn new(kind: BlockKind) -> Self {
    Self {
      kind,
      closed: false,
      complete: false,
      text: String::new(),
      phase: None,
      plaintext: String::new(),
      display: None,
      signature: String::new(),
      ciphertext: String::new(),
      replay_item: None,
      call_id: None,
      name: None,
      arguments: String::new(),
    }
  }

  /// A reasoning block as the message it becomes. The stream events are wire-neutral, so the
  /// format of its opaque material is what `replay` - the producing protocol's rules - says it is.
  fn into_reasoning(self, replay: &ReasoningReplay) -> Message {
    Message::Reasoning {
      source_model: None,
      metadata: Default::default(),
      opaque_kind: replay.classify_material(
        &self.signature,
        &self.ciphertext,
        self.replay_item.as_ref(),
      ),
      replay_item: self.replay_item,
      display: self.display.and_then(|d| Message::normalized_reasoning_display(&self.plaintext, d)),
      plaintext: self.plaintext,
      signature: self.signature,
      ciphertext: self.ciphertext,
    }
  }
}

impl StreamAccumulator {
  pub fn new() -> Self {
    Self::default()
  }

  /// Selects protocol-specific replay rules for interrupted reasoning. Without a protocol,
  /// reasoning is display-only; text and completed tool calls can still be retained.
  /// Transparent reasoning prefixes can be replayed before completion; opaque payloads cannot.
  pub fn for_protocol(protocol: super::ModelUseProtocol) -> Self {
    Self { replay: protocol.get_reasoning_replay(), ..Self::default() }
  }

  /// Carries the account reading the opening reply held into the rebuilt [`Response`].
  ///
  /// That reading arrives with the reply head, before the first event, so it is handed over here
  /// rather than streamed; `None` leaves [`Response::account_state`] empty.
  #[must_use]
  pub fn with_account_state(mut self, account_state: Option<AccountState>) -> Self {
    self.account_state = account_state;
    self
  }

  /// Takes one event, or reports the contract violation it caused.
  pub fn feed(&mut self, event: StreamEvent) -> Result<(), Error> {
    if self.stop_reason.is_some() {
      return Err(build_violation_error("event after the stop event"));
    }
    match event {
      StreamEvent::Checkpoint { revision } => {
        self.checkpoint = None;
        self.checkpoint = Some((revision, Box::new(self.clone())));
        Ok(())
      }
      StreamEvent::Rewind { revision } => {
        let (saved, state) = self
          .checkpoint
          .take()
          .ok_or_else(|| build_violation_error("rewind without checkpoint"))?;
        if saved != revision {
          return Err(build_violation_error("checkpoint revision mismatch"));
        }
        *self = *state;
        self.checkpoint = Some((saved, Box::new(self.clone())));
        Ok(())
      }
      StreamEvent::Recovering { .. } | StreamEvent::InputTokens { .. } => Ok(()),
      StreamEvent::BlockStart { index, kind } => self.open(index, kind),
      StreamEvent::AssistantPhase { index, phase } => {
        let block = self
          .blocks
          .get_mut(&index)
          .filter(|block| block.kind == BlockKind::Text)
          .ok_or_else(|| build_violation_error("assistant phase without a text block"))?;
        block.phase = Some(phase);
        Ok(())
      }
      StreamEvent::TextDelta { index, delta } => {
        self.get_block_mut(index, BlockKind::Text)?.text.push_str(&delta);
        Ok(())
      }
      StreamEvent::ReasoningDelta { index, delta } => {
        self.get_block_mut(index, BlockKind::Reasoning)?.plaintext.push_str(&delta);
        Ok(())
      }
      StreamEvent::ReasoningDisplayDelta { index, delta } => {
        self
          .get_block_mut(index, BlockKind::Reasoning)?
          .display
          .get_or_insert_default()
          .push_str(&delta);
        Ok(())
      }
      StreamEvent::ReasoningSignatureDelta { index, signature } => {
        self.get_block_mut(index, BlockKind::Reasoning)?.signature.push_str(&signature);
        Ok(())
      }
      StreamEvent::ReasoningCiphertextDelta { index, ciphertext } => {
        self.get_block_mut(index, BlockKind::Reasoning)?.ciphertext.push_str(&ciphertext);
        Ok(())
      }
      StreamEvent::ReasoningReplayItem { index, item } => {
        self.get_block_mut(index, BlockKind::Reasoning)?.replay_item = Some(item);
        Ok(())
      }
      StreamEvent::ToolUseDelta { index, call_id, name, arguments } => {
        let block = self.get_block_mut(index, BlockKind::ToolUse)?;
        if call_id.is_some() {
          block.call_id = call_id;
        }
        if name.is_some() {
          block.name = name;
        }
        block.arguments.push_str(&arguments);
        Ok(())
      }
      StreamEvent::BlockEnd { index } => self.close(index),
      StreamEvent::BlockComplete { index } => {
        let block = self
          .blocks
          .get_mut(&index)
          .ok_or_else(|| build_violation_error("completion before block start"))?;
        if !block.closed || block.complete {
          return Err(build_violation_error("invalid block completion"));
        }
        block.complete = true;
        Ok(())
      }
      StreamEvent::Usage(usage) => {
        self.usage = Some(usage);
        Ok(())
      }
      StreamEvent::Account(account_state) => {
        self.account_state = Some(account_state);
        Ok(())
      }
      StreamEvent::UpstreamCompaction { index, id, encrypted_content } => {
        self.items.insert(
          index,
          Message::UpstreamCompaction { metadata: Default::default(), id, encrypted_content },
        );
        Ok(())
      }
      StreamEvent::Stop(reason) => {
        self.stop_reason = Some(reason);
        Ok(())
      }
    }
  }

  /// Consumes the accumulator and returns the assembled response.
  ///
  /// Messages leave in index order, which is the order the protocol numbered them rather than the
  /// order they happened to close in; a whole item takes the place its index gives it among the
  /// blocks.
  pub fn finish(self) -> Result<Response, Error> {
    let stop_reason =
      self.stop_reason.ok_or_else(|| build_violation_error("stream ended without a stop event"))?;
    let mut messages: Vec<Message> = Vec::new();
    let mut items: VecDeque<(u32, Message)> = self.items.into_iter().collect();
    for (index, block) in self.blocks {
      // A whole item handed over before this block keeps the place its index gives it.
      while items.front().is_some_and(|(at, _)| *at < index) {
        let (_, item) = items.pop_front().expect("the front was just seen");
        messages.push(item);
      }
      if !block.closed {
        return Err(build_violation_error(&format!("stream ended with block {index} still open")));
      }
      match block.kind {
        BlockKind::Text => match messages.last_mut() {
          Some(Message::Assistant { content, phase: None, .. }) if block.phase.is_none() => {
            content.push(ContentBlock::Text { text: block.text });
          }
          _ => messages.push(Message::Assistant {
            phase: block.phase,
            metadata: Default::default(),
            content: vec![ContentBlock::Text { text: block.text }],
          }),
        },
        BlockKind::Reasoning => messages.push(block.into_reasoning(&self.replay)),
        BlockKind::ToolUse => {
          let call_id = block.call_id.ok_or_else(|| {
            build_violation_error(&format!("tool block {index} closed without a call id"))
          })?;
          let name = block.name.ok_or_else(|| {
            build_violation_error(&format!("tool block {index} closed without a name"))
          })?;
          let arguments = parse_tool_arguments(&block.arguments).map_err(|_| {
            Error::Malformed(format!("arguments of streamed tool block {index} are not valid JSON"))
          })?;
          messages.push(Message::ToolUse {
            metadata: Default::default(),
            call_id,
            name,
            arguments,
          });
        }
      }
    }
    messages.extend(items.into_iter().map(|(_, item)| item));
    Ok(Response {
      messages,
      stop_reason,
      usage: self.usage.unwrap_or_default(),
      account_state: self.account_state,
    })
  }

  fn open(&mut self, index: u32, kind: BlockKind) -> Result<(), Error> {
    if self.blocks.contains_key(&index) {
      return Err(build_violation_error(&format!("block {index} is opened twice")));
    }
    self.blocks.insert(index, Block::new(kind));
    Ok(())
  }

  fn get_block_mut(&mut self, index: u32, kind: BlockKind) -> Result<&mut Block, Error> {
    let block = self
      .blocks
      .get_mut(&index)
      .ok_or_else(|| build_violation_error(&format!("event for block {index} before it opened")))?;
    if block.kind != kind {
      return Err(build_violation_error(&format!(
        "{kind:?} event for block {index}, which is {:?}",
        block.kind
      )));
    }
    if block.closed {
      return Err(build_violation_error(&format!("event for block {index} after it closed")));
    }
    Ok(block)
  }

  fn close(&mut self, index: u32) -> Result<(), Error> {
    let block = self
      .blocks
      .get_mut(&index)
      .ok_or_else(|| build_violation_error(&format!("block {index} closed before it opened")))?;
    if block.closed {
      return Err(build_violation_error(&format!("block {index} is closed twice")));
    }
    if block.kind == BlockKind::ToolUse {
      if block.call_id.is_none() {
        return Err(build_violation_error(&format!("tool block {index} closed without a call id")));
      }
      if block.name.is_none() {
        return Err(build_violation_error(&format!("tool block {index} closed without a name")));
      }
    }
    block.closed = true;
    Ok(())
  }
}

/// A protocol decoder broke the stream contract.
fn build_violation_error(message: &str) -> Error {
  Error::Malformed(format!("stream contract: {message}"))
}
