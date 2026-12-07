//! Permission-aware host adapter for extension discovery and independent tool invocation.
mod host;
use super::*;
use crate::extensions::catalog::{self, Permission, Registration};
use serde::Deserialize;
use serde_json::{Value, json};
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Discovery {
  action: String,
  #[serde(default)]
  tags: Vec<String>,
  #[serde(default)]
  tool: Option<String>,
}
pub(super) fn specification() -> crate::protocol::Tool {
  crate::protocol::Tool {
    name: "extension_tools".into(),
    description: r#"Discover enabled extension tools by tag before inspecting their usage. Pass tags to search (for example ["search"], ["fetch"], ["image"], ["video"], ["audio"], ["transcription"]) to avoid listing unrelated tools. search returns compact tool names and summaries only; inspect returns the selected tool's full schema, examples and service capabilities. Then call that named tool with its own parameters."#.into(),
    input_schema: json!({
      "type": "object",
      "additionalProperties": false,
      "required": ["action"],
      "properties": {
        "action": {"type": "string", "enum": ["search", "inspect"]},
        "tags": {
          "type": "array",
          "maxItems": 16,
          "items": {"type": "string", "maxLength": 64},
          "description": "Filter tags (all supplied tags must match), e.g. image, video, audio, speech, transcription, search, fetch, editing, mask."
        },
        "tool": {"type": "string"}
      }
    }),
  }
}
impl SessionTools {
  pub(super) async fn execute_extension(
    &self,
    call: &ToolCall,
    control: &ExecutionControl,
  ) -> ToolOutcome {
    let allowed = |permission| match permission {
      Permission::ImageGeneration => self.image_generate_on.load(Ordering::Acquire),
      Permission::VideoGeneration => self.video_generate_on.load(Ordering::Acquire),
      Permission::AudioGeneration => self.audio_generate_on.load(Ordering::Acquire),
      Permission::Transcription => self.audio_transcribe_on.load(Ordering::Acquire),
      Permission::WebSearch => self.web_search_on.load(Ordering::Acquire),
      Permission::WebFetch => self.web_fetch_on.load(Ordering::Acquire),
    };
    let target = catalog::find(&call.name);
    let mut catalogs = Vec::new();
    for registration in catalog::registrations() {
      if target.is_some_and(|target| target.permission != registration.permission)
        || !allowed(registration.permission)
        || catalogs.iter().any(|(permission, _)| *permission == registration.permission)
      {
        continue;
      }
      let listing = match registration.permission {
        Permission::ImageGeneration => (self.image_generate.1)(),
        Permission::VideoGeneration => {
          provider_listing(self.slot.clone(), Capability::VideoGenerate)()
        }
        Permission::AudioGeneration => {
          provider_listing(self.slot.clone(), Capability::AudioGenerate)()
        }
        Permission::Transcription => {
          provider_listing(self.slot.clone(), Capability::AudioTranscribe)()
        }
        Permission::WebSearch => provider_listing(self.slot.clone(), Capability::WebSearch)(),
        Permission::WebFetch => provider_listing(self.slot.clone(), Capability::WebFetch)(),
      };
      match listing {
        Ok(listing) => catalogs.push((registration.permission, listing)),
        Err(error) => return ToolOutcome::Failed(error),
      }
    }
    if catalogs.is_empty() {
      return ToolOutcome::Failed("extensions are disabled for this session".into());
    }
    let services_for = |registration: &Registration| {
      let Some((_, catalog)) =
        catalogs.iter().find(|(permission, _)| *permission == registration.permission)
      else {
        return Vec::new();
      };
      catalog
        .default_order
        .iter()
        .filter_map(|id| catalog.providers.iter().find(|p| &p.id == id))
        .filter(|p| {
          p.available && p.enabled && registration.service_presets.contains(&p.preset.as_str())
        })
        .map(|p| {
          let mut capabilities = serde_json::Map::new();
          if let Some(video) = &p.video {
            capabilities.insert("video".into(), json!(video));
          }
          if let Some(image_options) = p.image_options {
            capabilities.insert("image_options".into(), json!(image_options));
          }
          if let Some(reference_images) = p.reference_images {
            capabilities.insert("reference_images".into(), json!(reference_images));
          }
          if let Some(mask_editing) = p.mask_editing {
            capabilities.insert("mask_editing".into(), json!(mask_editing));
          }
          if let Some(markup_editing) = p.markup_editing {
            capabilities.insert("markup_editing".into(), json!(markup_editing));
          }
          if let Some(image_required) = p.image_required {
            capabilities.insert("image_required".into(), json!(image_required));
          }
          let mut service = serde_json::Map::new();
          service.insert("id".into(), json!(p.id));
          service.insert("name".into(), json!(p.name));
          if let Some(model) = &p.model {
            service.insert("model".into(), json!(model));
          }
          service.insert("preset".into(), json!(p.preset));
          service.insert("capabilities".into(), Value::Object(capabilities));
          Value::Object(service)
        })
        .collect::<Vec<_>>()
    };
    if call.name == catalog::DISCOVERY_TOOL {
      let args: Discovery = match call.parse_arguments() {
        Ok(v) => v,
        Err(e) => return ToolOutcome::Failed(e),
      };
      if args.tags.len() > 16 || args.tags.iter().any(|v| v.len() > 64) {
        return ToolOutcome::Failed("too many or oversized tags".into());
      }
      let output = match args.action.as_str() {
        "search" if args.tool.is_none() => {
          let tools = catalog::registrations()
            .iter()
            .filter_map(|registration| {
              let matches = args.tags.iter().all(|tag| {
                registration.tags.iter().any(|known| known.eq_ignore_ascii_case(tag.trim()))
              });
              let services = services_for(registration);
              (matches && !services.is_empty()).then(|| {
                json!({
                  "tool": registration.name,
                  "summary": registration.summary
                })
              })
            })
            .collect::<Vec<_>>();
          json!({"tools":tools})
        }
        "inspect" if args.tags.is_empty() => {
          let Some(registration) = args.tool.as_deref().and_then(catalog::find) else {
            return ToolOutcome::Failed("unknown extension tool".into());
          };
          let services = services_for(registration);
          if services.is_empty() {
            return ToolOutcome::Failed("extension tool is unavailable".into());
          }
          json!({"extension":registration.extension,
            "tool":registration.tool(),
            "examples":(registration.examples)(), "services":services})
        }
        _ => return ToolOutcome::Failed("invalid discovery request".into()),
      };
      return ToolOutcome::Report {
        text: output.to_string(),
        metadata: Value::Null,
        output,
        failed: false,
      };
    }
    let Some(registration) = catalog::find(&call.name) else {
      return ToolOutcome::Failed("unknown extension tool".into());
    };
    if !allowed(registration.permission) {
      return ToolOutcome::Failed("extension is disabled for this session".into());
    }
    let mut arguments = call.arguments.clone();
    let model = if registration.model_override {
      match arguments.as_object_mut().and_then(|args| args.remove("model")) {
        None => None,
        Some(Value::String(model)) => {
          if let Err(error) = catalog::validate_model(&model) {
            return ToolOutcome::Failed(error);
          }
          Some(model)
        }
        _ => return ToolOutcome::Failed("model must be a string".into()),
      }
    } else {
      None
    };
    let invocation = match (registration.parse)(arguments) {
      Ok(value) => value,
      Err(error) => return ToolOutcome::Failed(error),
    };
    let submission = crate::application::media_generation::Submission::default();
    let host = host::Adapter {
      tools: self,
      registration,
      services: services_for(registration),
      call_id: &call.call_id,
      model: model.as_deref(),
      control,
      submission: &submission,
    };
    match control.run_until_cancelled(invocation.execute(&host)).await {
      Some(Ok(report)) => ToolOutcome::Report {
        text: report.text,
        output: report.output,
        metadata: report.metadata,
        failed: false,
      },
      Some(Err(crate::extensions::invocation::Failure::Rejected(error))) => {
        ToolOutcome::Failed(error)
      }
      Some(Err(crate::extensions::invocation::Failure::Unknown(error))) => {
        ToolOutcome::Unknown(error)
      }
      None
        if matches!(registration.permission, Permission::WebSearch | Permission::WebFetch)
          || (matches!(
            registration.permission,
            Permission::VideoGeneration | Permission::AudioGeneration
          ) && !submission.cancel()) =>
      {
        ToolOutcome::Cancelled
      }
      None => ToolOutcome::Unknown(format!(
        "{} interrupted; inspect existing jobs before resubmitting",
        registration.name
      )),
    }
  }
}
