//! Shared session capability: direct model tool and traced shell bridge commands.
use super::{
  app::App,
  bridge_access,
  command_trace::CommandTrace,
  error::ApplicationError,
  peer_commands::{self as peers, Changes, List, NewSession, ParentChange, Send},
  session::SessionSlot,
};
use crate::{
  protocol::Tool,
  session::{ToolCall, ToolOutcome},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum SessionRequest {
  List {
    #[serde(default, skip_serializing_if = "List::is_empty")]
    input: List,
  },
  Show {
    target: String,
  },
  #[serde(alias = "spawn")]
  Create {
    input: NewSession,
  },
  Configure {
    target: String,
    input: Changes,
  },
  Parent {
    target: String,
    input: ParentChange,
  },
  Archive {
    target: String,
  },
  Delete {
    target: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    force: bool,
  },
  Send {
    target: String,
    input: Send,
  },
}
pub fn specification() -> Tool {
  Tool {
    name: "session".into(),
    description: r#"Manage sessions by name, ID, or environment alias ($WISH_SESSION_ID_0 is yourself). list includes all sessions by default; list input {scope:"root"} lists top-level sessions, or {parent} lists direct children. create (also spawn) makes a child of this session unless input.top_level is true; input also accepts name, instructions, model, provider, cwd, shell. configure {name,model,provider,instructions} and parent {parent} may change yourself or a session you made; set parent to null for top-level. delete and archive only target sessions you created, not yourself. An archive can include descendants on creator-linked branches, but merely mounting a session does not grant archive rights. send {text} queues input and wakes the target; replies need a send of their own."#.into(),
    input_schema: json!({"type":"object","properties":{
      "action":{"type":"string","enum":["list","show","create","spawn","configure","parent","archive","delete","send"]},
      "force":{"type":"boolean","description":"Only for delete: stop running work before deleting a leaf"},
      "target":{"type":"string","description":"Session name or ID"},
      "input":{"type":"object","properties":{
        "name":{"type":"string"},"instructions":{"type":"string"},"model":{"type":"string"},
        "provider":{"type":"string"},"cwd":{"type":"string"},"shell":{"type":"boolean"},
        "top_level":{"type":"boolean"},"scope":{"type":"string","enum":["root","all"]},
        "parent":{"type":"string","nullable":true,"description":"Parent session ID, alias or name (null explicitly clears it for parent action)"},
        "text":{"type":"string","x-preserve-whitespace":true}
      },"additionalProperties":false}
    },"required":["action"],"additionalProperties":false}),
  }
}
pub fn parse_request(arguments: &Value) -> Result<SessionRequest, ApplicationError> {
  let invalid = |reason: String| {
    ApplicationError::invalid(crate::tool::arguments::error(
      "session",
      reason,
      r#"{"action":"list"}"#,
    ))
  };
  let mut schema = specification().input_schema;
  if arguments["action"] == "parent" {
    // Keep explicit null for promotion to top-level. Serde checks the nullable field's type;
    // providers such as Antigravity need a single advertised type plus `nullable`.
    let input = &mut schema["properties"]["input"];
    input["required"] = json!(["parent"]);
    input["properties"]["parent"] = json!({});
  }
  let normalized = crate::tool::arguments::normalize(arguments, &schema).map_err(invalid)?;
  serde_json::from_value(normalized).map_err(|error| invalid(error.to_string()))
}
pub async fn execute(
  app: Arc<App>,
  slot: Arc<SessionSlot>,
  mut request: SessionRequest,
) -> Result<Value, ApplicationError> {
  let parent = match &mut request {
    SessionRequest::Show { target }
    | SessionRequest::Configure { target, .. }
    | SessionRequest::Archive { target }
    | SessionRequest::Delete { target, .. }
    | SessionRequest::Send { target, .. } => {
      *target = slot.aliases.expand(target)?;
      None
    }
    SessionRequest::List { input } => input.parent.as_mut(),
    SessionRequest::Parent { target, input } => {
      *target = slot.aliases.expand(target)?;
      input.parent.as_mut()
    }
    SessionRequest::Create { .. } => None,
  };
  if let Some(parent) = parent {
    *parent = slot.aliases.expand(parent)?;
  }
  app.lifecycle.require_open()?;
  slot.require_live()?;
  let id = slot.get_descriptor().id;
  match request {
    SessionRequest::List { input } => peers::list_inner(app, id, slot, input).await,
    SessionRequest::Show { target } => peers::show_inner(app, (id, target), slot).await,
    SessionRequest::Create { input } => peers::create_inner(app, slot, input).await,
    SessionRequest::Configure { target, input } => {
      peers::configure_inner(app, (id, target), slot, input).await
    }
    SessionRequest::Parent { target, input } => {
      peers::set_parent_inner(app, target, slot, input).await
    }
    SessionRequest::Archive { target } => peers::archive_inner(app, target, slot).await,
    SessionRequest::Delete { target, force } => {
      peers::delete_inner(app, (id, target), slot, force).await.map(|()| json!({"deleted":true}))
    }
    SessionRequest::Send { target, input } => {
      peers::send_inner(app, (id, target), slot, input).await
    }
  }
}
async fn command(
  app: Arc<App>,
  id: String,
  token: Option<&str>,
  request: SessionRequest,
) -> Result<Value, ApplicationError> {
  let slot = bridge_access::authenticate_session(&app, &id, token).await?;
  if !slot.get_descriptor().tools.shell {
    return Err(ApplicationError::conflict("shell is disabled for this session"));
  }
  let call = ToolCall {
    call_id: uuid::Uuid::new_v4().to_string(),
    name: "session".into(),
    arguments: serde_json::to_value(&request).map_err(ApplicationError::internal)?,
  };
  let trace = CommandTrace::start(&app, slot.clone(), call).await?;
  let result = app.lifecycle.until_shutdown(execute(app.clone(), slot.clone(), request)).await?;
  let outcome = match &result {
    Ok(value) => ToolOutcome::Success(value.clone()),
    Err(error) => ToolOutcome::Failed(error.to_string()),
  };
  let outcome = super::env_aliases::shorten_outcome(&slot.aliases, &slot.management, outcome).await;
  trace.finish(&outcome).await?;
  match result {
    Ok(value) => Ok(match outcome {
      ToolOutcome::SuccessWithProjection { model_output, .. } => model_output,
      _ => value,
    }),
    Err(error) => Err(error),
  }
}

pub async fn list(
  app: Arc<App>,
  id: String,
  token: Option<&str>,
  input: List,
) -> Result<Value, ApplicationError> {
  command(app, id, token, SessionRequest::List { input }).await
}

pub async fn show(
  app: Arc<App>,
  (id, target): (String, String),
  token: Option<&str>,
) -> Result<Value, ApplicationError> {
  command(app, id, token, SessionRequest::Show { target }).await
}

pub async fn create(
  app: Arc<App>,
  id: String,
  token: Option<&str>,
  input: NewSession,
) -> Result<Value, ApplicationError> {
  command(app, id, token, SessionRequest::Create { input }).await
}

pub async fn configure(
  app: Arc<App>,
  (id, target): (String, String),
  token: Option<&str>,
  input: Changes,
) -> Result<Value, ApplicationError> {
  command(app, id, token, SessionRequest::Configure { target, input }).await
}

pub async fn set_parent(
  app: Arc<App>,
  (id, target): (String, String),
  token: Option<&str>,
  input: ParentChange,
) -> Result<Value, ApplicationError> {
  command(app, id, token, SessionRequest::Parent { target, input }).await
}

pub async fn archive(
  app: Arc<App>,
  (id, target): (String, String),
  token: Option<&str>,
) -> Result<Value, ApplicationError> {
  command(app, id, token, SessionRequest::Archive { target }).await
}

pub async fn delete(
  app: Arc<App>,
  (id, target): (String, String),
  token: Option<&str>,
  force: bool,
) -> Result<(), ApplicationError> {
  command(app, id, token, SessionRequest::Delete { target, force }).await.map(|_| ())
}

pub async fn send(
  app: Arc<App>,
  (id, target): (String, String),
  token: Option<&str>,
  input: Send,
) -> Result<Value, ApplicationError> {
  command(app, id, token, SessionRequest::Send { target, input }).await
}
