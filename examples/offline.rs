//! No server, network, credentials or application. Exercise a tool turn and durable reopen.
use serde_json::json;
use wish_core::{
  Error,
  executor::{
    self, ExecutionControl,
    model::{CallResponse, ModelCaller, ModelStream},
    tool::ToolExecutor,
  },
  protocol::{ContentBlock, Message, Request, Response, StopReason, StreamEvent, Tool},
  session::{RunOutcome, Session, SessionConfig, SessionSender, ToolCall, ToolOutcome},
  storage::{Storage, StorageOptions},
};

struct Offline;
// This adapter returns buffered replies only.
impl ModelStream for Offline {
  async fn next(&mut self) -> Result<Option<StreamEvent>, Error> {
    Ok(None)
  }
}
impl ModelCaller for Offline {
  type Stream = Offline;
  async fn call(&self, request: &Request) -> Result<CallResponse<Offline>, Error> {
    let (message, stop_reason) = match request.conversation.last() {
      Some(Message::User { .. }) => (
        Message::ToolUse {
          metadata: json!(null),
          call_id: "one".into(),
          name: "double".into(),
          arguments: json!({"value":21}),
        },
        StopReason::ToolUse,
      ),
      Some(Message::ToolResult { call_id, content, .. })
        if call_id == "one" && content["output"] == 42 =>
      {
        (
          Message::Assistant {
            phase: None,
            metadata: json!(null),
            content: vec![ContentBlock::Text { text: content["output"].to_string() }],
          },
          StopReason::Stop,
        )
      }
      _ => return Err(Error::Build("unexpected conversation".into())),
    };
    Ok(CallResponse::Complete(Box::new(Response {
      messages: vec![message],
      stop_reason,
      usage: Default::default(),
      account_state: None,
    })))
  }
}
struct Double(SessionSender);
impl ToolExecutor for Double {
  async fn execute(&self, call: &ToolCall, _: &ExecutionControl) -> ToolOutcome {
    // Reading a snapshot here must neither block on the owner nor expose half a tool turn.
    let snap = self.0.snapshot().unwrap();
    assert!(matches!(snap.messages(), [Message::User { .. }]));
    match (call.name.as_str(), call.arguments["value"].as_i64().and_then(|v| v.checked_mul(2))) {
      ("double", Some(answer)) => ToolOutcome::Success(json!(answer)),
      _ => ToolOutcome::Failed("expected double(value: integer)".into()),
    }
  }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
  let dir = tempfile::tempdir()?;
  let open = || Storage::open(dir.path().join("agent.sqlite"), StorageOptions::default());
  let mut config = SessionConfig::new("offline");
  config.stream = false;
  config.tools.push(Tool {name:"double".into(), description:"Double an integer".into(),
    input_schema:json!({"type":"object","properties":{"value":{"type":"integer"}},"required":["value"]})});
  let storage = open()?;
  let mut session = Session::create(storage.clone(), "demo", config)?;
  session.create_sender().enqueue_message(Message::User {
    metadata: json!(null),
    content: vec![ContentBlock::Text { text: "Double 21".into() }],
  })?;
  let tools = Double(session.create_sender());
  let outcome =
    executor::run(&Offline, &mut session, &tools, &ExecutionControl::new(), |_| {}).await?;
  assert!(matches!(outcome, RunOutcome::Completed));
  drop(session);
  storage.shutdown()?;
  let reopened = Session::load(open()?, "demo")?;
  let entries = reopened.reader().get_entries();
  let last = entries.get(entries.len()? - 1)?.expect("persisted answer");
  assert!(
    matches!(&last.message,Message::Assistant {content,..} if matches!(content.as_slice(), [ContentBlock::Text {text}] if text=="42"))
  );
  println!("Restored the agent's tool-assisted answer: 42");
  Ok(())
}
