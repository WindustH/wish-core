//! The model a session calls: its provider's client, seen through the session. Each request gets
//! encrypted compaction items the provider cannot read replaced by
//! their handoff, and its images projected for what the model accepts - the stored conversation
//! keeps the originals. An upstream that refuses images turns them into file references for the
//! rest of the model's life.
mod turns;
use super::model_images::{ImageDelivery, ImageProjection, project_images};
use crate::application::{
  compaction_item,
  provider::{ModelClient, Provider},
};
use crate::{
  executor::model::{CallResponse, ModelCaller},
  protocol::error::Error,
  protocol::{
    Message, Request, TokenCount, UpstreamCompaction, UpstreamCompactionRequest,
    model_use::ModelUseProtocol,
  },
};
use serde_json::Value;
use std::{
  path::PathBuf,
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
};
pub(super) use turns::TurnHistory;

pub struct SessionModel {
  provider: Arc<Provider>,
  clients: Vec<Mutex<ModelClient>>,
  sticky_account: super::account_pool::Affinity,
  /// The session's blobs, where its images are saved for the model to be pointed at.
  blob_dir: PathBuf,
  /// Set once the upstream refused an image.
  rejected: AtomicBool,
  history: TurnHistory,
  pending: Mutex<Option<turns::Pending>>,
  instruction_observer: Option<super::model_observation::InstructionObserver>,
}
impl SessionModel {
  /// A model calling through `client`, the provider's own dressed for the session.
  pub fn new(
    provider: Arc<Provider>,
    blob_dir: PathBuf,
    decorate: impl Fn(&ModelClient) -> ModelClient,
  ) -> Self {
    let clients = if provider.accounts.is_empty() {
      vec![Mutex::new(decorate(&provider.client))]
    } else {
      provider.accounts.iter().map(|s| Mutex::new(decorate(&s.client))).collect()
    };
    Self {
      provider,
      clients,
      sticky_account: Default::default(),
      blob_dir,
      rejected: AtomicBool::new(false),
      history: Default::default(),
      pending: Default::default(),
      instruction_observer: None,
    }
  }
  /// Snapshot credentials once at a logical call boundary. Physical retries and native
  /// stream recovery retain that snapshot, including the original account identity.
  fn client(&self, i: usize, alternate: bool) -> ModelClient {
    let credentials = self
      .provider
      .accounts
      .get(i)
      .map_or(&self.provider.credentials, |s| &s.credentials)
      .read()
      .unwrap()
      .clone();
    let mut client = self.clients[i].lock().unwrap();
    if client.get_credentials() != &credentials {
      *client = client.clone().with_credentials(credentials);
    }
    client.clone().with_alternate(alternate)
  }
  pub(super) fn with_history(
    mut self,
    sender: crate::session::SessionSender,
    reader: crate::session::SessionReader,
    events: tokio::sync::broadcast::Sender<Value>,
    state: Arc<Mutex<super::model_observation::InstructionState>>,
    history: TurnHistory,
    affinity: super::account_pool::Affinity,
  ) -> Self {
    self.history = history;
    self.sticky_account = affinity;
    self.instruction_observer =
      Some(super::model_observation::InstructionObserver::new(sender, reader, events, state));
    self
  }
  async fn record_instructions(&self, original: &Request, request: &Request) -> Result<(), Error> {
    if let Some(observer) = &self.instruction_observer {
      observer.record(original, request).await?;
    }
    Ok(())
  }
  async fn prepare(&self, request: &Request) -> Result<(Request, bool), Error> {
    let (mut request, images, deliveries) =
      self.prepare_projection(request, ImageProjection::Send).await?;
    // Sending is a durable lifecycle action. The pure projection below never invents
    // prompt text; only committed admission events may supply an omission explanation.
    if let Some(observer) = &self.instruction_observer {
      request.conversation.extend(observer.record_images(deliveries).await?);
    }
    Ok((request, images))
  }
  async fn prepare_projection(
    &self,
    request: &Request,
    projection: ImageProjection,
  ) -> Result<(Request, bool, Vec<ImageDelivery>), Error> {
    let mut request = request.clone();
    compaction_item::project(&mut request.conversation, &self.provider.id);
    let (images, deliveries) = project_images(
      &self.provider.config.models,
      &request.model,
      &self.blob_dir,
      self.rejected.load(Ordering::Relaxed),
      &mut request.conversation,
      projection,
    )
    .await?;
    Ok((request, images, deliveries))
  }
  /// Read-only projection for inspection. This is current context, not a past wire request.
  pub async fn inspect(&self, request: &Request) -> Result<Value, Error> {
    let (projected, _, _) = self.prepare_projection(request, ImageProjection::Inspect).await?;
    let mut value =
      serde_json::to_value(projected).map_err(|error| Error::Build(error.to_string()))?;
    if let Some(messages) = value["conversation"].as_array_mut() {
      for message in messages {
        super::model_images::project_message_image_references(message);
      }
    }
    Ok(value)
  }
  async fn call_full(
    &self,
    original: &Request,
    client: &ModelClient,
  ) -> Result<CallResponse<<ModelClient as ModelCaller>::Stream>, Error> {
    let (request, images) = self.prepare(original).await?;
    self.record_instructions(original, &request).await?;
    let result = match client.call(&request).await {
      // Client has not handed out any event; partial stream failures never enter this branch.
      Err(error) if images && crate::protocol::http_error::rejects_image_input(&error) => {
        self.rejected.store(true, Ordering::Relaxed);
        let (request, _) = self.prepare(original).await?;
        self.record_instructions(original, &request).await?;
        client.call(&request).await
      }
      result => result,
    };
    result.map_err(|error| self.with_model_context(error, &request.model))
  }
  fn with_model_context(&self, error: Error, model: &str) -> Error {
    match error {
      Error::Upstream { status, code, message, retry_after_ms } => Error::Upstream {
        status,
        code,
        message: format!("provider `{}` model `{model}`: {message}", self.provider.id),
        retry_after_ms,
      },
      other => other,
    }
  }
}
impl ModelCaller for SessionModel {
  type Stream = <ModelClient as ModelCaller>::Stream;
  fn get_model_use_protocol(&self) -> Option<ModelUseProtocol> {
    Some(self.provider.client.get_model_use_protocol())
  }
  fn supports_upstream_compaction(&self) -> bool {
    self.provider.client.supports_upstream_compaction()
  }
  async fn validate_request(&self, request: &Request) -> Result<(), Error> {
    let needs_projection = request.conversation.iter().any(|message| match message {
      Message::UpstreamCompaction { .. } => true,
      Message::User { content, .. }
      | Message::Assistant { content, .. }
      | Message::System { content, .. }
      | Message::Developer { content, .. } => content.iter().any(|block| {
        matches!(
          block,
          crate::protocol::ContentBlock::Image { .. }
            | crate::protocol::ContentBlock::ImageRef { .. }
        )
      }),
      _ => false,
    });
    if !needs_projection {
      // Structural validation renders locally; it neither needs a ready account nor sets affinity.
      return self.provider.client.validate_request(request).await;
    }
    let (mut request, _, _) = self.prepare_projection(request, ImageProjection::Inspect).await?;
    // Compaction validates message structure, tool pairing and protocol capabilities.
    // Blob integrity is checked when sending; no file reads/Base64 are needed to probe a cut.
    for message in &mut request.conversation {
      let content = match message {
        Message::User { content, .. }
        | Message::Assistant { content, .. }
        | Message::System { content, .. }
        | Message::Developer { content, .. } => content,
        _ => continue,
      };
      for block in content {
        if let crate::protocol::ContentBlock::ImageRef { mime_type, .. } = block {
          *block = crate::protocol::ContentBlock::Image {
            mime_type: mime_type.clone(),
            data_base64: String::new(),
          };
        }
      }
    }
    self.provider.client.validate_request(&request).await
  }
  async fn count_tokens(&self, request: &Request) -> Result<Option<TokenCount>, Error> {
    if self.provider.client.get_token_count_protocol().is_none() {
      return Ok(None);
    }
    // A real provider count still receives actual image bytes; placeholders would change its meaning.
    let (request, _, _) = self.prepare_projection(request, ImageProjection::CountTokens).await?;
    let request = &request;
    self
      .provider
      .route(Some(&request.model), &self.sticky_account, |i, a| {
        let c = self.client(i, a);
        async move { ModelCaller::count_tokens(&c, request).await }
      })
      .await
      .map_err(|error| self.with_model_context(error, &request.model))
  }
  async fn compact_upstream(
    &self,
    request: &UpstreamCompactionRequest,
  ) -> Result<UpstreamCompaction, Error> {
    // The request's own tools, so its instructions read as in the conversation's requests.
    let mut projected = Request {
      model: request.model.clone(),
      conversation: vec![],
      stream: false,
      tools: request.tools.clone(),
      tool_choice: None,
      max_output_tokens: None,
      reasoning: None,
      cache: None,
    };
    projected.conversation = request.conversation.clone();
    let (projected, _) = self.prepare(&projected).await?;
    let projected = UpstreamCompactionRequest {
      model: request.model.clone(),
      conversation: projected.conversation,
      tools: request.tools.clone(),
      tool_choice: request.tool_choice,
      reasoning: request.reasoning.clone(),
      cache: request.cache.clone(),
    };
    let projected = &projected;
    let mut compaction = self
      .provider
      .route(Some(&request.model), &self.sticky_account, |i, a| {
        let c = self.client(i, a);
        async move { c.compact_upstream(projected).await }
      })
      .await
      .map_err(|error| self.with_model_context(error, &request.model))?;
    for message in &mut compaction.conversation {
      if matches!(message, Message::UpstreamCompaction { .. }) {
        compaction_item::set_provider(message, &self.provider.id);
      }
    }
    Ok(compaction)
  }
  async fn call_turn(
    &self,
    request: &Request,
    generation: usize,
  ) -> Result<CallResponse<Self::Stream>, Error> {
    self
      .provider
      .route(Some(&request.model), &self.sticky_account, |i, a| {
        self.continue_turn(request, generation, i, self.client(i, a))
      })
      .await
  }
  fn checkpoint(&self, messages: &[Message]) -> Option<Box<dyn FnOnce() + Send>> {
    self.pending.lock().unwrap().take()?.commit(messages, self.history.clone())
  }
  async fn call(&self, original: &Request) -> Result<CallResponse<Self::Stream>, Error> {
    self
      .provider
      .route(Some(&original.model), &self.sticky_account, |i, a| {
        let mut client = self.client(i, a);
        client.resources = None;
        async move { self.call_full(original, &client).await }
      })
      .await
  }
}
