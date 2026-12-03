//! Public Check details for the fixed Coding Plan MCP read adapters. Never carry input data.
use serde::Serialize;
use std::fmt;

macro_rules! labels {
  ($name:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
    pub(crate) enum $name {
      $(#[serde(rename = $label)] $variant),+
    }
    impl fmt::Display for $name {
      fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self { $(Self::$variant => $label),+ })
      }
    }
  };
}

labels!(Stage {
  Initialize => "initialize",
  InitializedNotification => "initialized_notification",
  ToolsList => "tools_list",
  ToolsCall => "tools_call",
  ResultDecode => "result_decode",
  ResultValidate => "result_validate",
});
labels!(Reason {
  ProtocolVersion => "protocol_version",
  ToolsCapability => "tools_capability",
  SessionMetadata => "session_metadata",
  MediaType => "media_type",
  BodyTooLarge => "body_too_large",
  SseFrame => "sse_frame",
  SseMissingReply => "sse_missing_reply",
  Json => "json",
  RpcVersion => "rpc_version",
  RpcId => "rpc_id",
  RpcEnvelope => "rpc_envelope",
  ListShape => "list_shape",
  ListCursor => "list_cursor",
  ToolNotFound => "tool_not_found",
  ToolDuplicate => "tool_duplicate",
  OutputSchema => "output_schema",
  InputSchema => "input_schema",
  RequiredArguments => "required_arguments",
  ArgumentSchema => "argument_schema",
  RefreshUnsupported => "refresh_unsupported",
  ToolResult => "tool_result",
  StructuredContent => "structured_content",
  TextBlock => "text_block",
  TextNotJson => "text_not_json",
  NestedTextNotJson => "nested_text_not_json",
  TextNestingLimit => "text_nesting_limit",
  TextValueType => "text_value_type",
  CredentialReflection => "credential_reflection",
  SearchResultList => "search_result_list",
  SearchEntry => "search_entry",
  SearchEntryUrl => "search_entry_url",
  ReaderShape => "reader_shape",
  ReaderBody => "reader_body",
});

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Diagnostic {
  stage: Stage,
  reason: Reason,
}
impl Diagnostic {
  pub(crate) const fn new(stage: Stage, reason: Reason) -> Self {
    Self { stage, reason }
  }
  pub(crate) const fn unsupported_feature(self) -> Option<&'static str> {
    match self.reason {
      Reason::InputSchema | Reason::RequiredArguments | Reason::ArgumentSchema => {
        Some("tool arguments")
      }
      Reason::RefreshUnsupported => Some("upstream cache bypass"),
      _ => None,
    }
  }
}
impl fmt::Display for Diagnostic {
  fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
    if let Some(feature) = self.unsupported_feature() {
      write!(out, "unsupported {feature} on Coding Plan MCP; no tool call was sent")?;
    } else {
      let subject = match self.stage {
        Stage::ResultDecode | Stage::ResultValidate => "tool result",
        _ => "reply",
      };
      write!(
        out,
        "malformed upstream payload: Coding Plan MCP returned an invalid or unsupported {subject}"
      )?;
    }
    write!(out, " [{}/{}]", self.stage, self.reason)
  }
}

pub(crate) fn http_message(status: u16) -> &'static str {
  match status {
    300..=399 => "Coding Plan MCP redirects are refused",
    401 => "Coding Plan MCP authentication was refused; check the selected account",
    403 => "Coding Plan MCP access was denied; check permissions on the selected account",
    429 => "Coding Plan MCP usage is limited; check the plan quota or try later",
    _ => "Coding Plan MCP HTTP request failed",
  }
}
