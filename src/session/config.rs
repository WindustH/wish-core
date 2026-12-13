use super::{Session, SessionError, SessionEvent, persistence::SessionRecord};
use crate::protocol::model_use::{
  request::{PromptCache, ReasoningConfig},
  tool::Tool,
};
use serde_json::Value;

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default)]
pub enum ToolMode {
  Serial,
  #[default]
  Parallel,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct RunOptions {
  pub tools: ToolMode,
  /// Yield running tools to background owners when actionable input is queued.
  #[serde(default)]
  pub background_tools_on_input: bool,
  #[serde(default)]
  pub budget: RunBudget,
}

/// Continuation limits for local summaries only. Conversation runs have no turn ceiling.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct RunBudget {
  // Format 21 stored this option. Read and discard it; never apply or re-emit it.
  #[serde(rename = "max_model_turns", skip_serializing)]
  _retired_turn_limit: Option<serde::de::IgnoredAny>,
  pub speculative_summary_segments: u32,
  pub speculative_summary_output_tokens: u64,
  pub mandatory_summary_segments: u32,
  pub mandatory_summary_output_tokens: u64,
}
impl Default for RunBudget {
  fn default() -> Self {
    Self {
      _retired_turn_limit: None,
      speculative_summary_segments: 2,
      speculative_summary_output_tokens: 32_768,
      mandatory_summary_segments: 4,
      mandatory_summary_output_tokens: 65_536,
    }
  }
}
impl RunBudget {
  pub fn validate(&self) -> Result<(), SessionError> {
    for (field, value, max) in [
      ("speculative_summary_segments", self.speculative_summary_segments.into(), 4),
      ("speculative_summary_output_tokens", self.speculative_summary_output_tokens, 65_536),
      ("mandatory_summary_segments", self.mandatory_summary_segments.into(), 8),
      ("mandatory_summary_output_tokens", self.mandatory_summary_output_tokens, 131_072),
    ] {
      if !(1..=max).contains(&value) {
        return Err(SessionError::InvalidRunBudget(format!("{field} must be between 1 and {max}")));
      }
    }
    Ok(())
  }
}

/// Session settings. Conversation is resolved from the active generation for each call.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct SessionConfig {
  pub model: String,
  pub stream: bool,
  #[serde(deserialize_with = "deserialize_tools")]
  pub tools: Vec<Tool>,
  pub max_output_tokens: Option<u64>,
  pub reasoning: Option<ReasoningConfig>,
  pub cache: Option<PromptCache>,
  pub run: RunOptions,
  #[serde(default)]
  pub compaction: Option<super::CompactionConfig>,
}

fn deserialize_tools<'de, D: serde::Deserializer<'de>>(
  deserializer: D,
) -> Result<Vec<Tool>, D::Error> {
  let mut tools = <Vec<Tool> as serde::Deserialize>::deserialize(deserializer)?;
  // Drop stale built-in definitions when reopening a saved config or context generation.
  // Historical tool calls/results are a different schema and remain untouched.
  tools.retain(|tool| {
    !matches!(
      tool.name.as_str(),
      "video_generate"
        | "audio_generate"
        | "audio_transcribe"
        | "deepseek_speech"
        | "deepseek_transcribe"
        | "elevenlabs_music"
        | "elevenlabs_sound"
        | "elevenlabs_speech"
        | "elevenlabs_transcribe"
        | "luma_video"
        | "minimax_speech"
        | "minimax_video"
        | "openai_speech"
        | "openai_transcribe"
        | "runninghub_video"
        | "runway_video"
        | "seedance_video"
        | "siliconflow_transcribe"
        | "xai_speech"
        | "xai_transcribe"
        | "xai_video"
        | "xiaoyunque_video"
    )
  });
  Ok(tools)
}

pub(super) fn deserialize_optional_tools<'de, D: serde::Deserializer<'de>>(
  deserializer: D,
) -> Result<Option<Vec<Tool>>, D::Error> {
  #[derive(serde::Deserialize)]
  #[serde(transparent)]
  struct StoredTools(#[serde(deserialize_with = "deserialize_tools")] Vec<Tool>);
  Ok(<Option<StoredTools> as serde::Deserialize>::deserialize(deserializer)?.map(|tools| tools.0))
}

impl SessionConfig {
  pub fn new(model: impl Into<String>) -> Self {
    Self {
      model: model.into(),
      stream: true,
      tools: Vec::new(),
      max_output_tokens: None,
      reasoning: None,
      cache: None,
      run: RunOptions::default(),
      compaction: None,
    }
  }
  /// Refuses settings no session can run with.
  pub fn validate(&self) -> Result<(), SessionError> {
    self.run.budget.validate()?;
    match &self.compaction {
      Some(compaction) => compaction.validate(),
      None => Ok(()),
    }
  }
}

/// Latest descriptor settings committed with the engine edit. The catalog is only its mirror.
/// No path, owner, permissions, environment, or instructions text is duplicated here.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsCommit {
  pub revision: u64,
  pub updated_at: u64,
  pub name: String,
  pub provider: String,
  pub pending: Option<(String, SessionConfig)>,
}

impl Session {
  pub fn settings_commit(&self) -> Option<&SettingsCommit> {
    self.record.settings_commit.as_ref()
  }
  pub fn read_settings_commit(
    storage: &crate::storage::Storage,
    id: &str,
  ) -> Result<Option<SettingsCommit>, SessionError> {
    let key = Self::build_key(id);
    storage.rehearse(move |tx| match tx.load_object::<SessionRecord>(&key) {
      Ok(record) => Ok(record.settings_commit.clone()),
      Err(crate::storage::StorageError::NotFound(_)) => Ok(None),
      Err(error) => Err(error.into()),
    })
  }

  pub fn get_metadata(&self) -> &Value {
    &self.record.metadata
  }
  pub fn set_metadata(&mut self, value: Value) -> Result<(), SessionError> {
    self.update(move |tx| tx.put_metadata(value))
  }
  /// Owner-local revision for invalidating transient host work on a settings edit.
  pub fn settings_epoch(&self) -> u64 {
    self.settings_epoch
  }
  pub fn get_config(&self) -> &SessionConfig {
    &self.record.config
  }
  pub fn set_config(&mut self, config: SessionConfig) -> Result<(), SessionError> {
    self.require_stable()?;
    config.validate()?;
    self.update(move |tx| tx.put_config(config))?;
    self.settings_epoch = self.settings_epoch.wrapping_add(1);
    Ok(())
  }
  pub fn edit_settings(
    &mut self,
    config: Option<SessionConfig>,
    metadata: Option<Value>,
    custom: Option<String>,
    commit: SettingsCommit,
  ) -> Result<(), SessionError> {
    self.require_stable()?;
    if let Some(config) = &config {
      config.validate()?;
    }
    let changed = config.is_some() || custom.is_some();
    self.update_with_durability(true, move |tx| {
      if let Some(config) = config {
        tx.put_config(config)?;
      }
      if let Some(metadata) = metadata {
        tx.put_metadata(metadata)?;
      }
      if let Some(custom) = custom {
        tx.put_custom_instructions(custom)?;
      }
      tx.record.settings_commit = Some(commit);
      settings_edit_gate("before_commit");
      Ok(())
    })?;
    if changed {
      self.settings_epoch = self.settings_epoch.wrapping_add(1);
    }
    settings_edit_gate("after_commit");
    Ok(())
  }
}

impl super::persistence::SessionTransaction<'_, '_> {
  fn put_metadata(&mut self, value: Value) -> Result<(), SessionError> {
    self.record.metadata = value.clone();
    self.record_event(SessionEvent::MetadataUpdated(value))?;
    Ok(())
  }
  fn put_config(&mut self, config: SessionConfig) -> Result<(), SessionError> {
    for id in [self.record.active, self.record.standby] {
      let mut generation = self.load_generation(id)?;
      generation.config = config.clone();
      self.save_generation(&generation)?;
    }
    self.record.config = config.clone();
    self.record_event(SessionEvent::ConfigUpdated(Box::new(config)))?;
    Ok(())
  }
}

impl Session {
  /// Keep the active prefix while making a tool change explicit to the model. The exact
  /// target tool set and instruction are installed at the next generation boundary.
  pub fn defer_instruction_config(
    &mut self,
    source: String,
    text: String,
    notice: String,
    immediate: SessionConfig,
    next_tools: Vec<Tool>,
  ) -> Result<(), SessionError> {
    self.require_stable()?;
    immediate.validate()?;
    self.update(move |tx| {
      tx.record.next_generation_instructions.insert(source.clone(), text.clone());
      tx.record.next_generation_tools = Some(next_tools);
      tx.record.config = immediate.clone();
      for id in [tx.record.active, tx.record.standby] {
        let mut generation = tx.load_generation(id)?;
        generation.config = immediate.clone();
        tx.save_generation(&generation)?;
      }
      tx.append_input(crate::protocol::Message::System {
        metadata: serde_json::json!({"next_generation_instruction":{"source":source,"text":text}}),
        content: vec![crate::protocol::ContentBlock::Text { text: notice }],
      }, super::InputMode::Steer)?;
      tx.record_event(SessionEvent::ConfigUpdated(Box::new(immediate)))?;
      Ok(())
    })?;
    self.settings_epoch = self.settings_epoch.wrapping_add(1);
    Ok(())
  }
  /// Rebind a saved delivery target on upgrade, without changing the current
  /// generation's presentation or rewriting any sealed generations.
  pub fn refresh_deferred_catalog(
    &mut self,
    tools: Vec<Tool>,
    instructions: String,
  ) -> Result<(), SessionError> {
    const SOURCE: &str = "wish_agent_instructions";
    let Some(saved) = self.record.next_generation_tools.as_ref() else { return Ok(()) };
    if saved == &tools
      && self.record.next_generation_instructions.get(SOURCE) == Some(&instructions)
    {
      return Ok(());
    }
    self.update(move |tx| {
      tx.record.next_generation_tools = Some(tools);
      tx.record.next_generation_instructions.insert(SOURCE.into(), instructions);
      Ok(())
    })
  }
  pub fn has_deferred_instruction(&self, source: &str) -> bool {
    self.record.next_generation_instructions.contains_key(source)
  }
  /// Persist a managed system instruction before use. Changed instructions start a new
  /// generation, preserving the previous generation's message references and configuration.
  pub fn set_system_instruction_config(
    &mut self,
    source: String,
    text: String,
    config: SessionConfig,
  ) -> Result<(), SessionError> {
    use super::{EntryId, EntryOrigin, GenerationStatus};
    use crate::protocol::{ContentBlock, Message};
    self.require_stable()?;
    config.validate()?;
    let changed = self.update(move |tx| {
      let active = tx.load_generation(tx.record.active)?;
      let ids = tx.store.read_from::<EntryId>(&active.entries, 0)?;
      let desired = Message::System {
        metadata: serde_json::json!({"source":source}),
        content: vec![ContentBlock::Text { text }],
      };
      let mut positions = Vec::new();
      let mut changed = false;
      for (position, id) in ids.iter().enumerate() {
        let entry = tx.load_entry(**id)?;
        if let Message::System { metadata, .. } = &entry.message
          && metadata["source"] == source
        {
          positions.push(position);
          changed |=
            serde_json::to_value(&entry.message).ok() != serde_json::to_value(&desired).ok();
        }
      }
      let config_changed =
        serde_json::to_value(&tx.record.config).ok() != serde_json::to_value(&config).ok();
      if changed || positions.is_empty() {
        let entry = tx.store_entry(desired, EntryOrigin::Context)?;
        let list = tx.allocate_list::<EntryId>()?;
        if positions.is_empty() {
          tx.store.append_item(&list, &entry)?;
        }
        for (position, id) in ids.iter().enumerate() {
          tx.store.append_item(&list, &if positions.contains(&position) { entry } else { **id })?;
        }
        tx.record.config = config.clone();
        let cursor = active.compaction_cursor
          + u64::from(positions.is_empty() && active.compaction_cursor > 0);
        let next = tx.append_generation(GenerationStatus::Active, list, cursor, None)?;
        tx.switch_active(next)?;
        let stored = tx.load_entry(entry)?;
        tx.record_history(super::history::Fact::Message(&stored), None)?;
        tx.reset_standby()?;
      } else if config_changed {
        tx.record.config = config.clone();
        for id in [tx.record.active, tx.record.standby] {
          let mut generation = tx.load_generation(id)?;
          generation.config = config.clone();
          tx.save_generation(&generation)?;
        }
      }
      if config_changed {
        tx.record_event(SessionEvent::ConfigUpdated(Box::new(config)))?;
      }
      Ok(config_changed || changed || positions.is_empty())
    })?;
    if changed {
      self.settings_epoch = self.settings_epoch.wrapping_add(1);
    }
    Ok(())
  }
}

// A special test binary parks at the exact transaction boundary until the harness kills it.
fn settings_edit_gate(point: &str) {
  #[cfg(feature = "settings-edit-test-faults")]
  if std::env::var("WISH_SETTINGS_EDIT_TEST_POINT").as_deref() == Ok(point)
    && let Some(marker) = std::env::var_os("WISH_SETTINGS_EDIT_TEST_MARKER")
    && std::fs::write(marker, point).is_ok()
  {
    std::thread::park_timeout(std::time::Duration::from_secs(15));
  }
  let _ = point;
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn retired_media_tool_definitions_are_discarded_on_load() {
    let mut config = SessionConfig::new("test");
    config.tools =
      ["runway_video", "xai_speech", "openai_transcribe", "openai_image", "external_tool"]
        .map(|name| Tool { name: name.into(), description: String::new(), input_schema: json!({}) })
        .into();
    let pending = serde_json::to_value(&config.tools).unwrap();
    let deferred = deserialize_optional_tools(pending).unwrap().unwrap();
    assert_eq!(
      deferred.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(),
      ["openai_image", "external_tool"]
    );
    let decoded: SessionConfig =
      serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap();
    assert_eq!(
      decoded.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(),
      ["openai_image", "external_tool"]
    );
  }
}
