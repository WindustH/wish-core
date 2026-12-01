//! Session-authenticated command access to the same capabilities exposed as model tools.
use super::{app::App, bridge_access, error::ApplicationError};
use crate::{
  executor::{ExecutionControl, tool::ToolExecutor},
  session::{ToolCall, ToolOutcome},
};
use serde_json::Value;
use std::sync::Arc;

pub async fn execute(
  app: Arc<App>,
  id: String,
  token: Option<&str>,
  name: String,
  arguments: Option<Value>,
) -> Result<Value, ApplicationError> {
  let slot = bridge_access::authenticate_session(&app, &id, token).await?;
  app.lifecycle.require_open()?;
  let switches = slot.get_descriptor().tools;
  if !switches.shell {
    return Err(ApplicationError::conflict("shell is disabled for this session"));
  }
  use crate::capability::Capability;
  let capability = Capability::from_command(&name)
    .filter(|capability| {
      matches!(
        capability,
        Capability::ExtensionDiscovery
          | Capability::Browser
          | Capability::Blob
          | Capability::History
          | Capability::WebFetch
          | Capability::WebSearch
          | Capability::AskUser
          | Capability::ImageGenerate
          | Capability::VideoGenerate
          | Capability::AudioGenerate
          | Capability::AudioTranscribe
      )
    })
    .ok_or_else(ApplicationError::not_found)?;
  let enabled = switches.enabled(capability);
  let specification = if let Some(registration) = crate::extensions::catalog::find(&name) {
    registration.tool()
  } else {
    slot
      .tools
      .specifications(capability)
      .into_iter()
      .find(|tool| {
        if name == "extension_tools" {
          tool.name == name
        } else {
          capability != Capability::History || tool.name == name
        }
      })
      .ok_or_else(ApplicationError::not_found)?
  };
  if !enabled {
    return Err(ApplicationError::conflict(format!("{name} is disabled for this session")));
  }
  let Some(arguments) = arguments else {
    return Ok(
      serde_json::json!({"description":specification.description,"input_schema":specification.input_schema}),
    );
  };
  let call =
    ToolCall { call_id: uuid::Uuid::new_v4().to_string(), name: specification.name, arguments };
  slot.check_admission()?;
  // Independent extension commands can write media or fetch captures without a model run.
  // Browser launches take their lease at the instance registry; blob commands use publication.
  let _admission = (!matches!(capability, Capability::Browser | Capability::Blob))
    .then(|| slot.admit())
    .transpose()?;
  let trace = super::command_trace::CommandTrace::start(&app, slot.clone(), call.clone()).await?;
  let control = ExecutionControl::new();
  let _cancel = control.cancel_on_drop();
  let outcome = app.lifecycle.until_shutdown(slot.tools.execute(&call, &control)).await?;
  if let Err(error) = trace.finish(&outcome).await {
    eprintln!("recording completed command: {error}");
  }
  match outcome {
    ToolOutcome::Report { mut output, failed: false, .. } => {
      slot.aliases.shorten_value(&mut output);
      Ok(output)
    }
    ToolOutcome::SuccessWithInput { mut output, .. } if name == "browser" => {
      slot.aliases.shorten_value(&mut output);
      Ok(output)
    }
    ToolOutcome::SuccessWithProjection { model_output, .. } => Ok(model_output),
    ToolOutcome::Report { text, .. } => Err(ApplicationError::invalid(text)),
    ToolOutcome::Success(mut output) | ToolOutcome::SuccessWithMetadata { mut output, .. } => {
      slot.aliases.shorten_value(&mut output);
      Ok(output)
    }
    ToolOutcome::Failed(message) => Err(ApplicationError::invalid(message)),
    ToolOutcome::Cancelled => Err(ApplicationError::conflict("command cancelled")),
    ToolOutcome::Unknown(message) => Err(ApplicationError::unknown(message)),
    _ => Err(ApplicationError::internal("unsupported command result")),
  }
}
