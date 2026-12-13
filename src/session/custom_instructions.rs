//! The custom system instruction is an engine-owned slot, not a mutable history entry or
//! user-writable metadata. Its projection is applied afresh when building a request.
use super::{
  Entry, EntryId, EntryOrigin, Session, SessionError, SessionEvent, persistence::SessionTransaction,
};
use crate::protocol::{ContentBlock, Message};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_BYTES: usize = 64 * 1024;
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomInstructions {
  Text(String),
  LegacyAmbiguous,
}

impl Session {
  /// None means an old active instruction might exist; it does not mean an empty slot.
  pub fn custom_instructions(&self) -> Option<&str> {
    match &self.record.custom_instructions {
      Some(CustomInstructions::Text(text)) => Some(text.as_str()),
      Some(CustomInstructions::LegacyAmbiguous) => None,
      None if !self.legacy_instructions_ambiguous => Some(""),
      None => None,
    }
  }
  /// Classify older data without promoting, changing, or deleting any imported message.
  /// Only loaded legacy slots need this; list/status index reads never inspect history.
  pub(super) fn classify_legacy_instructions(&self) -> Result<bool, SessionError> {
    if self.record.custom_instructions.is_some() {
      return Ok(false);
    }
    if legacy_metadata(&self.record.metadata) {
      return Ok(true);
    }
    self.read(|tx| {
      for id in [tx.record.active, tx.record.standby] {
        let generation = tx.load_generation(id)?;
        if tx.has_legacy_system(generation.entries, 0)? {
          return Ok(true);
        }
      }
      tx.has_legacy_system(tx.record.queue.clone(), tx.record.queue_head)
    })
  }
}

pub fn legacy_metadata(metadata: &Value) -> bool {
  metadata.get("agent_custom").is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
}

// Only recognize the application's own generated prefixes when classifying old sessions.
fn agent_prefix(text: &str) -> bool {
  text.starts_with("# Wish commands\n") || text.starts_with("# Script environment\n") || text.starts_with("# Wish tools\n") || text.starts_with("You are the agent operating this session. Use the provided tools to complete the user's task.")
}
fn environment_prefix(text: &str) -> bool {
  text.starts_with("# Execution environment\nShell type:")
    || text.starts_with("# Execution environment\nShell is off.")
}

fn possible_legacy_segment(entry: &Entry) -> bool {
  let Message::System { metadata, content } = &entry.message else { return false };
  let Some(ContentBlock::Text { text }) = content.first() else { return true };
  // No legacy custom source is trusted as ownership. These well-known generated shapes are
  // not candidates for the unmarked old Web/peer custom System, or the queued peer change.
  // An arbitrary unmarked System is conservatively ambiguous, regardless of textual equality.
  if content.len() != 1 {
    return true;
  }
  if entry.origin == EntryOrigin::Input {
    let next = &metadata["next_generation_instruction"];
    if matches!(next["source"].as_str(), Some("wish_environment" | "wish_agent_instructions"))
      && next["text"].as_str().is_some_and(|replacement| {
        (environment_prefix(replacement) && text.ends_with(replacement))
          || (agent_prefix(replacement)
            && text.starts_with("Tool availability changed. Follow these settings"))
      })
    {
      return false;
    }
  }
  !match metadata["source"].as_str() {
    Some("wish_agent_instructions") => agent_prefix(text),
    Some("wish_environment") => {
      environment_prefix(text)
        || (entry.origin == EntryOrigin::Context
          && text == super::restore::RESTORED_ENVIRONMENT_NOTICE)
    }
    _ => false,
  }
}

impl SessionTransaction<'_, '_> {
  fn has_legacy_system(
    &mut self,
    list: crate::storage::ListId,
    from: u64,
  ) -> Result<bool, SessionError> {
    let mut at = from;
    loop {
      let page = self.store.read_page::<EntryId>(&list, at, 64)?;
      for id in page.items {
        if possible_legacy_segment(self.load_entry(*id)?.as_ref()) {
          return Ok(true);
        }
      }
      match page.next {
        Some(next) => at = next,
        None => return Ok(false),
      }
    }
  }

  pub(super) fn put_custom_instructions(&mut self, text: String) -> Result<(), SessionError> {
    if matches!(&self.record.custom_instructions, Some(CustomInstructions::Text(previous)) if previous == &text)
    {
      return Ok(());
    }
    // Immutable history of settings changes; not an enqueued message or generation entry.
    self.record_event(SessionEvent::Application(if text.is_empty() {
      json!({"type":"custom_instructions_changed","operation":"clear"})
    } else {
      json!({"type":"custom_instructions_changed","operation":"set","text":text})
    }))?;
    self.record.custom_instructions = Some(CustomInstructions::Text(text));
    Ok(())
  }
}

impl CustomInstructions {
  pub(super) fn request_message(&self) -> Option<Message> {
    match self {
      Self::Text(text) if !text.is_empty() => Some(Message::System {
        metadata: json!({"source":"wish_custom_instructions"}),
        content: vec![ContentBlock::Text { text: text.clone() }],
      }),
      _ => None,
    }
  }
}
