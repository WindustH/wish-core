//! Session capability settings and policy; identities live in the neutral capability catalog.
use crate::capability::Capability;
use serde::{Deserialize, Serialize};

/// How an enabled capability is presented to the model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDelivery {
  // Compatibility for stored sessions without a delivery field; new-session defaults live in config.
  #[default]
  Tool,
  Command,
}
fn enabled_by_default() -> bool {
  true
}
fn command_delivery() -> ToolDelivery {
  ToolDelivery::Command
}

// Accept old session and default-tool settings without adding retired switches to runtime state.
// Keep rejecting unrelated unknown keys, as for other settings.
macro_rules! deserialize_tool_settings {
  ($type:ident { $( $(#[$attr:meta])* $field:ident: $kind:ty, )* }) => {
    impl<'de> Deserialize<'de> for $type {
      fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
          $( $(#[$attr])* $field: $kind, )*
          #[serde(rename = "video_generate")]
          _video_generate: Option<serde::de::IgnoredAny>,
          #[serde(rename = "video_generate_delivery")]
          _video_generate_delivery: Option<serde::de::IgnoredAny>,
          #[serde(rename = "audio_generate")]
          _audio_generate: Option<serde::de::IgnoredAny>,
          #[serde(rename = "audio_generate_delivery")]
          _audio_generate_delivery: Option<serde::de::IgnoredAny>,
          #[serde(rename = "audio_transcribe")]
          _audio_transcribe: Option<serde::de::IgnoredAny>,
          #[serde(rename = "audio_transcribe_delivery")]
          _audio_transcribe_delivery: Option<serde::de::IgnoredAny>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self { $( $field: wire.$field, )* })
      }
    }
  }
}

// One field declaration defines the durable settings, optional patch, and conversions.
// Preserve existing serde names/defaults: older session records use this exact shape.
macro_rules! tool_settings {
  ($( $(#[$attribute:meta])* pub $name:ident: $kind:ty, )*) => {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
    pub struct ToolSwitches { $( pub $name: $kind, )* }
    #[derive(Clone, Copy, Default, Serialize)]
    pub struct ToolChanges { $( pub $name: Option<$kind>, )* }
    deserialize_tool_settings!(ToolSwitches { $( $(#[$attribute])* $name: $kind, )* });
    deserialize_tool_settings!(ToolChanges { $( $name: Option<$kind>, )* });
    impl ToolSwitches {
      pub fn apply_changes(self, changes: ToolChanges) -> Self {
        Self { $( $name: changes.$name.unwrap_or(self.$name), )* }
      }
    }
    impl From<ToolSwitches> for ToolChanges {
      fn from(switches: ToolSwitches) -> Self { Self { $( $name: Some(switches.$name), )* } }
    }
  }
}
tool_settings! {

  /// Session files, enabled for older records that predate this switch.
  #[serde(default = "enabled_by_default")]
  pub blob: bool,
  #[serde(default = "command_delivery")]
  pub blob_delivery: ToolDelivery,

  #[serde(default = "enabled_by_default")]
  pub history_search: bool,
  #[serde(default)]
  pub history_search_delivery: ToolDelivery,
  /// The simple `shell` tool and session task commands.
  pub shell: bool,
  #[serde(default = "command_delivery")]
  pub task_delivery: ToolDelivery,
  #[serde(default)]
  pub web_fetch_delivery: ToolDelivery,
  #[serde(default)]
  pub web_search_delivery: ToolDelivery,
  #[serde(default)]
  pub ask_user_delivery: ToolDelivery,
  #[serde(default)] pub browser: bool,
  #[serde(default = "command_delivery")] pub browser_delivery: ToolDelivery,
  /// Questions to the user: `ask_user`.
  pub ask_user: bool,
  /// Whether `wish mcp` in the session's shell may reach the MCP servers. The model's request is
  /// the same either way, so switching it keeps the prompt cache.
  pub mcp: bool,
  /// Searches of the web: `web_search`, answered by the configured search providers.
  pub web_search: bool,
  #[serde(default)]
  pub web_fetch: bool,
  #[serde(default)]
  pub image_generate: bool,
  #[serde(default)]
  pub image_generate_delivery: ToolDelivery,
  /// Whether `wish skill` in the session's shell may read skills. Like `mcp`, it changes neither
  /// the tools nor the instructions, so switching it keeps the prompt cache.
  pub skills: bool,
  /// Whether `wish session` in the session's shell may see, make and message other sessions and
  /// sessions, or use the equivalent direct session tool.
  pub sessions: bool,
  #[serde(default = "command_delivery")]
  pub sessions_delivery: ToolDelivery,
}
impl ToolSwitches {
  /// Whether a tool of this name runs under these switches.
  pub(crate) fn allow(self, name: &str) -> bool {
    Capability::from_tool(name).is_some_and(|capability| self.enabled(capability))
  }
  pub(crate) fn enabled(self, capability: Capability) -> bool {
    match capability {
      Capability::ExtensionDiscovery => {
        crate::extensions::catalog::registrations().iter().any(|registration| {
          Capability::from_tool(registration.name)
            .is_some_and(|capability| self.enabled(capability))
        })
      }
      Capability::Image => true,
      Capability::Blob => self.blob,
      Capability::History => self.history_search,
      Capability::Shell | Capability::Task => self.shell,
      Capability::Sessions => self.sessions,
      Capability::Browser => self.browser,
      Capability::AskUser => self.ask_user,
      Capability::WebFetch => self.web_fetch,
      Capability::ImageGenerate => self.image_generate,
      Capability::WebSearch => self.web_search,
    }
  }
  pub(crate) fn delivery(self, capability: Capability) -> ToolDelivery {
    match capability {
      Capability::ExtensionDiscovery => {
        if crate::extensions::catalog::registrations().iter().any(|registration| {
          Capability::from_tool(registration.name)
            .is_some_and(|capability| self.advertised(capability))
        }) {
          ToolDelivery::Tool
        } else {
          ToolDelivery::Command
        }
      }
      Capability::History => self.history_search_delivery,
      Capability::Sessions => self.sessions_delivery,
      Capability::Task => self.task_delivery,
      Capability::Blob => self.blob_delivery,
      Capability::Browser => self.browser_delivery,
      Capability::AskUser => self.ask_user_delivery,
      Capability::WebFetch => self.web_fetch_delivery,
      Capability::ImageGenerate => self.image_generate_delivery,
      Capability::WebSearch => self.web_search_delivery,
      Capability::Image | Capability::Shell => ToolDelivery::Tool,
    }
  }
  pub(crate) fn advertised(self, capability: Capability) -> bool {
    self.enabled(capability) && (!self.shell || self.delivery(capability) == ToolDelivery::Tool)
  }
}
