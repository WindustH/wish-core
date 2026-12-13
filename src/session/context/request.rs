use super::{Generation, validate_tool_pairs};
use crate::protocol::{Message, Request, model_use::request::ToolChoice};
use crate::session::persistence::{SessionRecord, SessionTransaction};
use crate::session::statistics::ModelCallRecord;
use crate::session::{EntryId, Session, SessionConfig, SessionError, SessionSender, SessionState};
use crate::utils::time::Timestamp;

/// A generation's persisted entries and their one-for-one projection. The session's
/// custom instruction is request-only: it is always sent first but has no entry position.
pub(crate) struct EntryRequest {
  pub entries: Vec<EntryId>,
  pub messages: Vec<Message>,
  pub settings: Request,
  instruction: Option<Message>,
}
impl EntryRequest {
  pub fn instruction(&self) -> Option<&Message> {
    self.instruction.as_ref()
  }

  pub fn conversation_with(&self, messages: impl IntoIterator<Item = Message>) -> Vec<Message> {
    self.instruction.iter().cloned().chain(messages).collect()
  }

  pub fn request_with(&self, messages: impl IntoIterator<Item = Message>) -> Request {
    Request { conversation: self.conversation_with(messages), ..self.settings.clone() }
  }

  pub fn into_request(self) -> Request {
    Request {
      conversation: self
        .instruction
        .into_iter()
        .chain(self.messages.into_iter().filter(|m| m.get_metadata()["event_retired"] != true))
        .collect(),
      ..self.settings
    }
  }
}

impl Session {
  pub fn build_request(&self) -> Result<Request, SessionError> {
    self.read(|tx| tx.build_request())
  }
  /// Fork transfers the trusted instruction separately, never as imported System text.
  pub fn build_request_for_fork(&self) -> Result<Request, SessionError> {
    self.read(|tx| {
      let (_, mut context) = tx.build_active_context()?;
      context.instruction = None;
      Ok(context.into_request())
    })
  }
  pub(crate) fn build_active_context(&self) -> Result<(Generation, EntryRequest), SessionError> {
    self.read(|tx| tx.build_active_context())
  }
  /// The same projection for a compaction candidate, including legacy reasoning provenance.
  pub(crate) fn build_entry_context(
    &self,
    entries: Vec<EntryId>,
  ) -> Result<EntryRequest, SessionError> {
    self.read(move |tx| tx.build_entry_context(entries))
  }
}
impl SessionTransaction<'_, '_> {
  /// The request the active context makes, with the session's settings.
  pub fn build_request(&mut self) -> Result<Request, SessionError> {
    Ok(self.build_active_context()?.1.into_request())
  }
  pub(in crate::session) fn build_active_context(
    &mut self,
  ) -> Result<(Generation, EntryRequest), SessionError> {
    let generation = self.load_generation(self.record.active)?;
    let entries = self.store.read_from::<EntryId>(&generation.entries, 0)?;
    let context = self.build_entry_context(entries.iter().map(|id| **id).collect())?;
    Ok((generation, context))
  }
  fn build_entry_context(&mut self, entries: Vec<EntryId>) -> Result<EntryRequest, SessionError> {
    let instruction =
      self.record.custom_instructions.as_ref().and_then(|slot| slot.request_message());
    let mut messages = Vec::with_capacity(entries.len());
    for &id in &entries {
      let entry = self.load_entry(id)?;
      let mut message = entry.message.clone();
      // Old entries already retain their call id. Recover the model in this read-only
      // projection so retries, context inspection and forks need no history migration.
      if let Message::Reasoning { source_model, .. } = &mut message
        && source_model.is_none()
        && let Some(id) = entry.model_call_id
        && let Some(call) =
          self.store.get_item::<ModelCallRecord>(&self.record.model_calls, id.0)?
      {
        *source_model = Some(call.model.clone());
      }
      messages.push(message);
    }
    redact_legacy_entries(&mut messages, self.record.last_run.map(|r| r.sequence));
    let settings = self.record.config.build_request(Vec::new());
    Ok(EntryRequest { entries, messages, settings, instruction })
  }
}

impl SessionConfig {
  pub fn build_request(&self, conversation: Vec<Message>) -> Request {
    Request {
      model: self.model.clone(),
      stream: self.stream,
      tools: self.tools.clone(),
      tool_choice: Some(ToolChoice::Auto),
      max_output_tokens: self.max_output_tokens,
      reasoning: self.reasoning.clone(),
      cache: self.cache.clone(),
      conversation,
    }
  }
}

impl SessionSender {
  /// Atomically snapshot committed context without borrowing the running session.
  /// An in-flight tool batch is excluded as a whole, including its assistant turn.
  pub fn build_context_snapshot(&self) -> Result<Request, SessionError> {
    let key = self.key.clone();
    self.storage.rehearse(move |store| {
      let mut record = (*store.load_object::<SessionRecord>(&key)?).clone();
      let pending_tools = matches!(record.state, SessionState::ExecutingTools { .. });
      let mut request =
        SessionTransaction { record: &mut record, store, key: &key, recorded_at: Timestamp::now() }
          .build_request()?;
      if pending_tools {
        while matches!(
          request.conversation.last(),
          Some(Message::Assistant { .. } | Message::Reasoning { .. } | Message::ToolUse { .. })
        ) {
          request.conversation.pop();
        }
      }
      validate_tool_pairs(request.conversation.iter())?;
      Ok(request)
    })
  }
}
// Preserve historical retention limits and compaction positions without replaying transient instructions.
fn redact_legacy_entries(messages: &mut [Message], last: Option<u64>) {
  use crate::protocol::ContentBlock;
  let mut counts = std::collections::HashMap::new();
  for message in messages.iter_mut().rev() {
    let Message::User { metadata, content } = message else { continue };
    if metadata["source"] != "event_delivery" || !metadata["event_view"].is_object() {
      continue;
    }
    let view = &metadata["event_view"];
    let count = counts
      .entry(metadata["subscription"].as_str().unwrap_or_default().to_owned())
      .or_insert(0u64);
    *count += 1;
    if view["since"].as_u64() != last && view["keep"].as_u64().is_some_and(|keep| *count > keep) {
      metadata["event_retired"] = serde_json::Value::Bool(true);
      *content = vec![ContentBlock::Text { text: String::new() }];
    }
  }
}
