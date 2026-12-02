use super::*;

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
  pub order: Vec<String>,
  pub providers: BTreeMap<String, MediaProvider>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaProvider {
  pub preset: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub credential_id: Option<String>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub credential_ids: Vec<String>,
  pub model: String,
  #[serde(default)]
  pub base_url: Option<String>,
  #[serde(default = "crate::application::config::yes")]
  pub enabled: bool,
  #[serde(default = "crate::application::config::yes")]
  pub proxy_enabled: bool,
  #[serde(default)]
  pub parameters: Parameters,
}
crate::application::accounts::binding!(MediaProvider, "media provider");

#[derive(Clone, Serialize, Deserialize)]
pub struct MediaPreset {
  pub id: String,
  pub name: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub service: Option<crate::application::presets::PresetService>,
  pub brand: String,
  pub protocol: MediaProtocol,
  pub kind: MediaKind,
  pub model: String,
  pub base_url: String,
  pub account_presets: Vec<String>,
  pub docs_url: String,
  #[serde(default)]
  pub required_credentials: Vec<String>,
  #[serde(default)]
  pub optional_credentials: Vec<String>,
  #[serde(default)]
  pub defaults: Parameters,
  #[serde(default)]
  pub resolutions: Vec<String>,
  #[serde(default)]
  pub aspect_ratios: Vec<String>,
  #[serde(default)]
  pub video: Option<crate::extension_host::media::video::VideoCapabilities>,
}
pub fn presets() -> &'static Vec<MediaPreset> {
  static PRESETS: std::sync::OnceLock<Vec<MediaPreset>> = std::sync::OnceLock::new();
  PRESETS.get_or_init(|| {
    let mut presets: Vec<MediaPreset> =
      serde_json::from_value(serde_json::json!(crate::extensions::package::presets("media")))
        .expect("valid media presets");
    for preset in &mut presets {
      preset.video = preset.protocol.video_capabilities(&preset.model);
    }
    presets
  })
}
pub(super) fn preset(id: &str) -> Result<&'static MediaPreset, ApplicationError> {
  presets()
    .iter()
    .find(|p| p.id == id)
    .ok_or_else(|| ApplicationError::invalid(format!("unknown media preset {id}")))
}
impl MediaConfig {
  pub fn validate(
    &self,
    accounts: &BTreeMap<String, AccountConfig>,
    category: &str,
  ) -> Result<(), ApplicationError> {
    let mut seen = std::collections::HashSet::new();
    for id in &self.order {
      if !self.providers.contains_key(id) || !seen.insert(id) {
        return Err(
          ApplicationError::invalid("invalid media provider order")
            .with_code("media.invalid_order"),
        );
      }
    }
    for p in self.providers.values() {
      let spec = preset(&p.preset)?;
      if spec.kind != spec.protocol.kind() {
        return Err(ApplicationError::invalid(
          "extension preset kind does not match its implementation",
        ));
      }
      if (if spec.kind == MediaKind::Video {
        "video"
      } else if spec.kind == MediaKind::Transcription {
        "transcription"
      } else {
        "audio"
      }) != category
      {
        return Err(
          ApplicationError::invalid("provider belongs to a different media category")
            .with_code("media.category_mismatch"),
        );
      }
      let ids = p.validate_binding(accounts)?;
      if ids.is_empty() {
        return Err(
          ApplicationError::invalid("media service requires an account")
            .with_code("media.account_required"),
        );
      }
      for id in ids {
        let account = &accounts[id];
        if account
          .preset
          .as_deref()
          .is_some_and(|p| !spec.account_presets.iter().any(|allowed| allowed == p))
        {
          return Err(
            ApplicationError::invalid("account type is incompatible with this media provider")
              .with_code("media.account_incompatible"),
          );
        }
      }
      let base = p.base_url.as_deref().filter(|v| !v.is_empty()).unwrap_or(&spec.base_url);
      crate::extensions::shared::urls::validate_base_url(base)?;
      if p.model.is_empty() || p.model.len() > 200 {
        return Err(
          ApplicationError::invalid("invalid media model ID").with_code("media.invalid_model"),
        );
      }
      spec.protocol.validate_configuration(&p.model, &p.parameters).map_err(|_| {
        ApplicationError::invalid("Invalid media model or parameters")
          .with_code("media.invalid_parameters")
      })?;
    }
    Ok(())
  }
}
