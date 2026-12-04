//! Validate and create a session, including idempotent first-input submission.
use super::{
  app::App,
  error::{ApplicationError, SESSION_PROVIDER_UNAVAILABLE, blocking},
  instructions::apply_agent_instructions,
  session::{CreateSession, Descriptor, SessionSlot, ToolSwitches},
};
use crate::{
  session::{CustomInstructions, EntryOrigin, MAX_CUSTOM_INSTRUCTIONS, Session, legacy_metadata},
  utils::time::Timestamp,
};
use serde_json::json;
use std::sync::Arc;
impl App {
  pub async fn create_session(
    self: &Arc<Self>,
    input: CreateSession,
  ) -> Result<Arc<SessionSlot>, ApplicationError> {
    self.create_session_from(input, None).await
  }
  /// Prepare inherited resources before a new owner is published or can run.
  pub(super) async fn create_session_from(
    self: &Arc<Self>,
    mut input: CreateSession,
    source: Option<Arc<SessionSlot>>,
  ) -> Result<Arc<SessionSlot>, ApplicationError> {
    self.lifecycle.require_open()?;
    if input.parent_id.is_some() && input.folder.is_some() {
      return Err(ApplicationError::invalid(
        "a subagent belongs to its parent session, not a folder",
      ));
    }
    let custom_instructions = std::mem::take(&mut input.custom_instructions).take_text()?;
    if custom_instructions.as_ref().is_some_and(|text| text.len() > MAX_CUSTOM_INSTRUCTIONS) {
      return Err(ApplicationError::invalid("custom instructions exceed 64 KiB"));
    }
    let settings_digest =
      (input.first_input.is_some() && custom_instructions.is_some()).then(|| {
        let settings = json!({"instructions":custom_instructions,"name":input.name,
        "provider":input.provider,"config":input.config,"cwd":input.cwd,"folder":input.folder,
        "tools":input.tools,"metadata":input.metadata,"initial_messages":input.initial_messages});
        crate::storage::blobs::blob_id(settings.to_string().as_bytes())
      });
    let id = match input.first_input.as_ref() {
      Some(first) => uuid::Uuid::parse_str(&first.request_id)
        .map_err(|_| ApplicationError::invalid("first_input.request_id must be a UUID"))?
        .to_string(),
      None => uuid::Uuid::new_v4().to_string(),
    };
    let _draft_owner = if input.first_input.is_some() {
      Some(super::draft_uploads::lock_owner(self, &id).await)
    } else {
      None
    };
    // The owner guard protects this draft through adoption. Do not retain the global
    // inventory lock while normalizing images or initializing a session.
    // Serialize creation/replay so a retry after a lost response cannot enqueue the first input twice.
    let _creation = self.creation_lock.lock().await;
    let _opening = self.lock_session_open(&id).await;
    let db = self.management.clone();
    let release_id = id.clone();
    if blocking(move || Ok(db.releasing(&release_id)?)).await? {
      return Err(ApplicationError::conflict("session archive cleanup is pending"));
    }
    let initial_input_digest = input
      .first_input
      .as_ref()
      .map(|first| {
        serde_json::to_vec(first)
          .map(|bytes| crate::storage::blobs::blob_id(&bytes))
          .map_err(ApplicationError::internal)
      })
      .transpose()?;
    if input.first_input.is_some() {
      match self.open_session_locked(&id).await {
        Ok(slot) => {
          let existing = slot.get_descriptor();
          if existing.initial_input_digest != initial_input_digest
            || existing.initial_settings_digest != settings_digest
          {
            return Err(ApplicationError::conflict(
              "request_id was already used for different input or settings",
            ));
          }
          self.drafts.lock().await.adopted(&id);
          return Ok(slot);
        }
        Err(error) if error.kind == super::error::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
      }
    }
    if input.metadata.to_string().len() > 64 * 1024 {
      return Err(ApplicationError::invalid("session metadata exceeds 64 KiB"));
    }
    // Refuse the selected service without publishing the draft or changing the lookup's 404.
    self
      .get_provider(&input.provider)
      .map_err(|error| error.with_code(SESSION_PROVIDER_UNAVAILABLE))?;
    input.config.validate()?;
    if !input.cwd.is_absolute() {
      return Err(ApplicationError::invalid("cwd must be absolute"));
    }
    if !tokio::fs::metadata(&input.cwd)
      .await
      .map_err(|e| ApplicationError::invalid(e.to_string()))?
      .is_dir()
    {
      return Err(ApplicationError::invalid("cwd must be a directory"));
    }
    if !input.config.tools.is_empty() {
      return Err(ApplicationError::invalid(
        "tools are installed by the server; pass an empty tools array",
      ));
    }
    // Without a word from the request: no shell and no web search, and questions to the user and
    // MCP allowed. Web search stays off while no search provider could answer it.
    // Delivery defaults are copied once. Existing descriptors never follow global changes.
    let delivery_defaults = self.config_file.lock().await.config.defaults.tools;
    let baseline = if custom_instructions.is_some() {
      delivery_defaults
    } else {
      ToolSwitches {
        blob: delivery_defaults.blob,
        blob_delivery: delivery_defaults.blob_delivery,
        history_search: delivery_defaults.history_search,
        history_search_delivery: delivery_defaults.history_search_delivery,
        task_delivery: delivery_defaults.task_delivery,
        web_fetch_delivery: delivery_defaults.web_fetch_delivery,
        web_search_delivery: delivery_defaults.web_search_delivery,
        ask_user_delivery: delivery_defaults.ask_user_delivery,
        shell: false,
        browser: delivery_defaults.browser,
        browser_delivery: delivery_defaults.browser_delivery,
        ask_user: true,
        mcp: true,
        web_search: false,
        web_fetch: false,
        video_generate: delivery_defaults.video_generate,
        video_generate_delivery: delivery_defaults.video_generate_delivery,
        audio_transcribe: delivery_defaults.audio_transcribe,
        audio_transcribe_delivery: delivery_defaults.audio_transcribe_delivery,
        audio_generate: delivery_defaults.audio_generate,
        audio_generate_delivery: delivery_defaults.audio_generate_delivery,
        image_generate: delivery_defaults.image_generate,
        image_generate_delivery: delivery_defaults.image_generate_delivery,
        skills: true,
        sessions: delivery_defaults.sessions,
        sessions_delivery: delivery_defaults.sessions_delivery,
      }
    };
    let mut tools = baseline.apply_changes(input.tools);
    tools.web_search &= self.search.is_available(&self.get_service_accounts());
    tools.web_fetch &= self.fetch.available();
    let folder = input.folder.take();
    if let Some(folder) = folder.clone() {
      let management = self.management.clone();
      blocking(move || {
        if management.folder(&folder)?.is_none() {
          return Err(ApplicationError::invalid(format!("no folder `{folder}`")));
        }
        Ok(())
      })
      .await?;
    }
    let descriptor = Descriptor {
      temp_dir: Some(super::session_temp::allocate(&id)?),
      initial_input_digest,
      initial_settings_digest: settings_digest,
      pending_selection: None,
      created_by: input.created_by,
      parent_id: input.parent_id,
      id,
      provider: input.provider,
      cwd: input.cwd,
      tools,
      shell_override: source.as_ref().and_then(|slot| slot.get_descriptor().shell_override),
      created_at: Timestamp::now().0,
      updated_at: Timestamp::now().0,
      name: input.name,
      revision: 0,
    };
    let first_message = if let Some(first_input) = input.first_input {
      let directory = self.data_dir.blobs(&descriptor.id);
      match first_input.prepare(&directory).await {
        Ok(message) => Some(message),
        Err(error) => {
          super::draft_uploads::discard(self, &descriptor.id).await;
          return Err(error);
        }
      }
    } else {
      None
    };
    let start_run = first_message.is_some();
    // New explicit requests own only the new slot. Old clients retain their original initial
    // messages; a legacy metadata hint is enough to safely *refuse* replacement, never to claim it.
    let custom = if let Some(text) = custom_instructions {
      CustomInstructions::Text(text)
    } else if input.inherited_legacy_instructions || legacy_metadata(&input.metadata)
      || input.initial_messages.iter().any(|message| matches!(message, crate::protocol::Message::System { metadata, .. } if metadata["source"] == "instructions_changed"))
    {
      CustomInstructions::LegacyAmbiguous
    } else {
      CustomInstructions::Text(String::new())
    };
    for message in &mut input.initial_messages {
      message.normalize_new_input();
    }
    // Agent instructions may be inserted at the front; origins line up from the back.
    apply_agent_instructions(&mut input.initial_messages, tools);
    let effective_shell = match &descriptor.shell_override {
      Some(shell) => shell.resolve(&self.config_file.lock().await.config.proxy)?,
      None => self.shell.read().unwrap().clone(),
    };
    let environment = crate::protocol::Message::System {
      metadata: json!({"source":"wish_environment"}),
      content: vec![crate::protocol::ContentBlock::Text {
        text: super::instructions::environment_instruction(
          &effective_shell,
          &descriptor.cwd,
          descriptor.temp_dir.as_deref(),
        ),
      }],
    };
    if let Some(existing) = input.initial_messages.iter_mut().find(|message| matches!(message,crate::protocol::Message::System{metadata,..} if metadata["source"]=="wish_environment")) {
      *existing=environment;
    } else { input.initial_messages.insert(1,environment); }
    let inserted = input.initial_messages.len().saturating_sub(input.initial_origins.len());
    let origins = std::iter::repeat_n(EntryOrigin::Imported, inserted).chain(input.initial_origins);
    let initial: Vec<_> = input.initial_messages.into_iter().zip(origins).collect();
    let storage = self.storage.clone();
    let id = descriptor.id.clone();
    let blob_directory = self.data_dir.blobs(&id);
    let shell_directory = self.data_dir.shell(&id);
    let aliases_directory = blob_directory.clone();
    let session = blocking(move || {
      let aliases = super::env_aliases::Aliases::open(&aliases_directory)?;
      if let Some(source) = source {
        aliases.inherit(&source.aliases)?;
      }
      let session = Session::create_initialized(
        storage,
        &id,
        input.config,
        Some(input.metadata),
        initial,
        first_message,
        Some(custom),
      )?;
      // Fresh sessions already contain the public environment instruction.
      aliases.mark_announced()?;
      Ok(session)
    })
    .await;
    let session = match session {
      Ok(session) => session,
      Err(error) => {
        super::draft_uploads::discard(self, &descriptor.id).await;
        return Err(error);
      }
    };
    let id = descriptor.id.clone();
    let temporary = (descriptor.id.clone(), descriptor.temp_dir.clone());
    let slot = match self.open_slot(descriptor, session, folder.as_deref()).await {
      Ok(slot) => slot,
      Err(error) => {
        let (storage, management) = (self.storage.clone(), self.management.clone());
        if let Err(cleanup) = blocking(move || {
          let mut session = Session::load(storage, &id)?;
          session.delete()?;
          management.delete(&id)?;
          Ok(())
        })
        .await
        {
          eprintln!("rolling back session initialization: {cleanup}");
        } else {
          super::draft_uploads::discard(self, &temporary.0).await;
          let _ = tokio::fs::remove_dir_all(&shell_directory).await;
          let _ = super::session_temp::remove(&temporary.0, temporary.1.as_deref()).await;
        }
        return Err(error);
      }
    };
    self.sessions.lock().await.insert(slot.get_descriptor().id.clone(), slot.clone());
    if _draft_owner.is_some() {
      self.drafts.lock().await.adopted(&slot.get_descriptor().id);
    }
    if start_run {
      slot.schedule(self);
    }
    Ok(slot)
  }
}
