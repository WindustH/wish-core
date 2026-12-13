//! No application imports, server, credentials or provider. The host can choose its own policy.
use serde_json::json;
use wish_core::{
  Error,
  executor::{
    self, ExecutionControl,
    model::{CallResponse, ModelCaller, ModelStream, stateless},
    tool::ToolExecutor,
  },
  protocol::{ContentBlock, Message, Request, Response, StopReason, StreamEvent},
  session::{
    CommitMode, CompactionConfig, RunOutcome, Session, SessionConfig, SessionState, ToolCall,
    ToolOutcome,
  },
};

struct Host;
impl ModelStream for Host {
  async fn next(&mut self) -> Result<Option<StreamEvent>, Error> {
    Ok(None)
  }
}
impl ToolExecutor for Host {
  async fn execute(&self, _: &ToolCall, _: &ExecutionControl) -> ToolOutcome {
    panic!("no tools")
  }
}
fn user(s: &str) -> Message {
  Message::User { metadata: json!(null), content: vec![ContentBlock::Text { text: s.into() }] }
}
impl ModelCaller for Host {
  type Stream = Host;
  async fn call(&self, request: &Request) -> Result<CallResponse<Host>, Error> {
    let (messages, stop_reason) = match request.model.as_str() {
      "primary" => (vec![], StopReason::ContextLengthExceeded),
      "other" => (
        vec![Message::Assistant {
          phase: None,
          metadata: json!(null),
          content: vec![ContentBlock::Text { text: "short".into() }],
        }],
        StopReason::Stop,
      ),
      _ => panic!(),
    };
    Ok(CallResponse::Complete(Box::new(Response {
      messages,
      stop_reason,
      usage: Default::default(),
      account_state: None,
    })))
  }
}
#[tokio::test]
async fn only_the_host_replaces_context_even_with_legacy_budgets() {
  let mut config = SessionConfig::new("primary");
  config.stream = false;
  config.compaction = Some(CompactionConfig {
    trigger_tokens: 2,
    target_tokens: 1,
    segment_tokens: 1,
    estimator: Default::default(),
  });
  let mut session = Session::new(config).unwrap();
  let original = session.snapshot().unwrap().generation();
  session.create_sender().enqueue_message(user("large input")).unwrap();
  let result =
    executor::run(&Host, &mut session, &Host, &ExecutionControl::new(), |_| {}).await.unwrap();
  assert!(
    matches!(result,RunOutcome::ModelStopped(response) if response.stop_reason==StopReason::ContextLengthExceeded)
  );
  assert!(matches!(session.get_state(), SessionState::Suspended { .. }));
  let snap = session.snapshot().unwrap();
  assert_eq!(snap.generation(), original);
  let history = session.reader().get_history().len().unwrap();
  let mut request = snap.context().request();
  request.model = "other".into();
  request.conversation.push(user("summarize"));
  stateless::constrain_text_call(&Host, &mut request);
  let response = stateless::call_once(&Host, &request).await.unwrap();
  assert_eq!(history, session.reader().get_history().len().unwrap());
  assert_eq!(session.reader().get_model_calls().len().unwrap(), 1);
  let Message::Assistant { content, .. } = response.messages.into_iter().next().unwrap() else {
    panic!()
  };
  let mut context = snap.slice(0..snap.fixed_prefix_len()).unwrap();
  context.push(Message::User { metadata: json!(null), content });
  assert_ne!(session.commit_context(context, CommitMode::Exact).unwrap(), original);
  assert_eq!(json!(session.build_request().unwrap().conversation), json!([user("short")]));
  assert_eq!(session.get_config().model, "primary");
}
