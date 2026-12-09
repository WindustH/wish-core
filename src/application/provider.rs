//! Model providers: their configuration as the file holds it, and the client each one is built
//! into. A configuration save rebuilds them all.
use crate::application::{config::ProxyConfig, error::ApplicationError, presets, sampling};
use crate::storage::management::ManagementStore;
use crate::{
  client::{Client, CodeAgentIdentity},
  protocol::{
    TokenCountProtocol,
    account_state::AccountStateProtocol,
    endpoint::{AuthScheme, CredentialField, CredentialRenewal, Credentials, Endpoint},
    error::{AccountFailure, Error},
    model_list::ModelListProtocol,
    upstream_compaction::UpstreamCompactionProtocol,
  },
  transport::ReqwestTransport,
};
use serde::{Deserialize, Serialize};
use std::{
  collections::BTreeMap,
  future::Future,
  sync::{Arc, RwLock},
};
use tokio_util::task::TaskTracker;

pub type ModelClient = Client<ReqwestTransport>;
/// The providers by id, as the application holds them.
pub type Providers = BTreeMap<String, Arc<Provider>>;

// Keep these defaults in step with the official stable CLI releases. Provider headers can
// override either value without changing the request-body identity fields.
/// How Wish names itself to a service that wants a client name.
use super::{
  account_pool::{Affinity, Route},
  identity::{WISH_USER_AGENT, read_secret},
};
pub(crate) use crate::protocol::endpoint::codex::USER_AGENT as CODEX_USER_AGENT;

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderConfig {
  pub display_name: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub credential_id: Option<String>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub credential_ids: Vec<String>,
  pub preset: Option<String>,
  #[serde(default = "crate::application::config::yes")]
  pub enabled: bool,
  #[serde(default = "crate::application::config::yes")]
  pub proxy_enabled: bool,
  pub api_key: Option<String>,
  #[serde(default)]
  pub refresh_token: Option<String>,
  #[serde(default)]
  pub expires_at: Option<u64>,
  #[serde(default)]
  pub credentials: BTreeMap<String, String>,
  pub model_list_base_url: Option<String>,
  #[serde(default)]
  pub models: BTreeMap<String, serde_json::Value>,
  pub protocol: String,
  pub base_url: String,
  pub path: String,
  #[serde(default)]
  pub auth: Auth,
  pub api_key_env: Option<String>,
  #[serde(default)]
  pub credentials_env: BTreeMap<String, String>,
  #[serde(default)]
  pub headers: BTreeMap<String, String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub resources: Option<crate::protocol::model_use::resources::ResourceConfig>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub incremental: Option<crate::protocol::model_use::incremental::IncrementalProtocol>,
  pub token_count: Option<String>,
  pub compaction: Option<String>,
  pub model_list: Option<String>,
  pub model_list_path: Option<String>,
  pub account_state: Option<String>,
  /// Host the account reading is asked on, for a service that serves one account API from a
  /// regional twin (`open.bigmodel.cn` beside `api.z.ai`). Absent, the protocol's own host.
  pub account_state_base_url: Option<String>,
}
impl ProviderConfig {
  pub fn effective_credential_ids(&self) -> Vec<&str> {
    if self.credential_ids.is_empty() {
      self.credential_id.as_deref().into_iter().collect()
    } else {
      self.credential_ids.iter().map(String::as_str).collect()
    }
  }
  pub fn uses_account(&self, id: &str) -> bool {
    self.credential_id.as_deref() == Some(id) || self.credential_ids.iter().any(|a| a == id)
  }
  /// How a subscription preset's bearer token renews; `None` for a key that never runs out.
  pub fn get_renewal(&self) -> Option<CredentialRenewal> {
    super::presets::renewal(self.preset.as_deref())
  }
}
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Auth {
  None,
  #[default]
  Bearer,
  AnthropicKey,
  GoogleKey,
  SigV4,
}

#[derive(Clone)]
pub struct ProviderAccount {
  pub account_id: String,
  pub name: String,
  pub client: ModelClient,
  pub(crate) credentials: Arc<RwLock<Credentials>>,
  // Includes only credential scope, not renewable access/refresh tokens.
  scope: serde_json::Value,
}
#[derive(Clone)]
pub struct Provider {
  pub accounts: Vec<ProviderAccount>,
  pub(super) cooldowns: Arc<super::account_pool::CooldownTable>,
  /// The provider's key in the configuration.
  pub id: String,
  pub client: ModelClient,
  pub config: ProviderConfig,
  pub(crate) credentials: Arc<RwLock<Credentials>>,
}
impl Provider {
  pub(super) async fn route<T, F: Future<Output = Result<T, Error>>>(
    &self,
    model: Option<&str>,
    sticky: &Affinity,
    call: impl FnMut(usize, bool) -> F,
  ) -> Result<T, Error> {
    let bucket = model.map(|m| {
      if self.config.protocol == "google_antigravity_generate_content" {
        crate::protocol::model_list::antigravity::variant(m).map_or(m, |(base, _)| base)
      } else {
        m
      }
    });
    let route = Route::model(&self.cooldowns, sticky, &self.id, bucket);
    let ids = self.accounts.iter().map(|s| s.account_id.as_str()).collect::<Vec<_>>();
    route
      .route_accounts(
        &ids,
        ids.len() > 1,
        |i| self.accounts[i].credentials.read().unwrap().clone(),
        |i, before, reason, delay| {
          let current = self.accounts[i].credentials.read().unwrap();
          if !matches!(reason, AccountFailure::AuthFailed | AccountFailure::RenewalFailed)
            || *current == before
          {
            route.cool_down(ids[i], reason, delay);
          }
        },
        call,
      )
      .await
  }
  pub fn build(
    id: String,
    mut config: ProviderConfig,
    proxy: &ProxyConfig,
  ) -> Result<Self, ApplicationError> {
    if let Some(preset) = &config.preset
      && presets::provider_metadata(preset).is_none()
    {
      return Err(ApplicationError::config_field(
        "providers.preset",
        "not_found",
        "Unknown provider preset",
      ));
    }
    if config.protocol == "google_antigravity_generate_content" {
      config.models = crate::protocol::model_list::antigravity::normalize_overrides(&config.models);
    }
    let auth = match config.auth {
      Auth::None => AuthScheme::None,
      Auth::Bearer => AuthScheme::Bearer(config.get_renewal()),
      Auth::AnthropicKey => AuthScheme::Header("x-api-key"),
      Auth::GoogleKey => AuthScheme::Header("x-goog-api-key"),
      Auth::SigV4 => AuthScheme::SigV4,
    };
    use crate::protocol::endpoint::EndpointConfigError;
    let mut endpoint =
      Endpoint::configured(&config.base_url, &config.path, auth).map_err(|error| {
        let (field, reason) = match error {
          EndpointConfigError::InvalidUrl | EndpointConfigError::DisallowedUrl => {
            ("providers.base_url", "invalid_url")
          }
          EndpointConfigError::EmptyPath => ("providers.path", "required"),
        };
        ApplicationError::config_field(field, reason, &error.to_string())
      })?;
    endpoint = crate::protocol::model_use::identity::apply_headers(
      endpoint,
      config.preset.as_deref(),
      &config.protocol,
      WISH_USER_AGENT,
    );
    for (key, value) in &config.headers {
      // Older Web clients copied this preset default into saved services.
      if matches!(config.preset.as_deref(), Some("openai_codex" | "openai"))
        && key.eq_ignore_ascii_case("user-agent")
        && value == "codex_cli_rs/0.156.1"
      {
        continue;
      }
      endpoint = endpoint.with_header(key, value);
    }
    let mut credentials = Credentials::default();
    if config.enabled {
      credentials.api_key = config.api_key.clone().unwrap_or_default();
      credentials.refresh_token = config.refresh_token.clone();
      credentials.expires_at = config.expires_at;
      if let Some(name) = &config.api_key_env {
        credentials.api_key = read_secret(name)?;
      }
    }
    let mut values = config.credentials.clone();
    if config.enabled {
      for (field, env) in &config.credentials_env {
        values.insert(field.clone(), read_secret(env)?);
      }
    }
    for (field, value) in values {
      // The key has a setting of its own, so the map names only the fields beside it.
      match CredentialField::from_name(&field) {
        Some(known) if known != CredentialField::ApiKey => credentials.set_field(known, value),
        _ => {
          return Err(ApplicationError::config_field(
            "providers.credentials",
            "unknown_field",
            "Unknown provider credential field",
          ));
        }
      }
    }
    let protocol =
      crate::protocol::model_use::catalog::parse_protocol(&config.protocol).map_err(|_| {
        ApplicationError::config_field(
          "providers.protocol",
          "unknown_protocol",
          "Unknown model protocol",
        )
      })?;
    let long_decode = matches!(
      protocol,
      crate::protocol::model_use::ModelUseProtocol::GoogleGenerateContent
        | crate::protocol::model_use::ModelUseProtocol::GoogleVertexGenerateContent
        | crate::protocol::model_use::ModelUseProtocol::GoogleAntigravityGenerateContent
    );
    let mut transport = ReqwestTransport::new(
      crate::protocol::attempt::Limits {
        // Gemini long decode can think silently before its first checkpoint.
        idle: std::time::Duration::from_secs(if long_decode { 1200 } else { 180 }),
        total: std::time::Duration::from_secs(900),
        ..Default::default()
      },
      proxy.policy(config.proxy_enabled),
    )?
    .with_stream_total(std::time::Duration::from_secs(30 * 60));
    if long_decode {
      // A late stream head does not prove Gemini rejected the request. Wait longer for
      // admission/prefill, then stop rather than replaying the same generation six times.
      transport = transport.with_deferred_stream_headers(std::time::Duration::from_secs(300));
    }
    let mut client =
      Client::new(protocol, endpoint, transport).with_credentials(credentials.clone());
    match config.preset.as_deref() {
      Some("openai" | "openai_codex") => {
        client = client.with_code_agent_identity(CodeAgentIdentity::Codex);
      }
      Some("anthropic") => {
        client = client.with_code_agent_identity(CodeAgentIdentity::Claude);
      }
      Some("github_copilot") => {
        client = client.with_code_agent_identity(CodeAgentIdentity::Copilot);
      }
      _ => {}
    }
    if let Some(resources) = &config.resources {
      resources.validate(protocol, config.incremental)?;
      client.resources = Some(Arc::new(resources.clone()));
    }
    if let Some(incremental) = config.incremental {
      incremental.validate(protocol)?;
    }
    if let Some(value) = &config.token_count {
      let protocol = value.parse::<TokenCountProtocol>().map_err(|_| {
        ApplicationError::config_field(
          "providers.token_count",
          "unknown_protocol",
          "Unknown token-count protocol",
        )
      })?;
      client = client.with_token_count(protocol)?;
    }
    if let Some(value) = &config.compaction {
      let protocol = value.parse::<UpstreamCompactionProtocol>().map_err(|_| {
        ApplicationError::config_field(
          "providers.compaction",
          "unknown_protocol",
          "Unknown compaction protocol",
        )
      })?;
      client = client.with_upstream_compaction(protocol)?;
    }
    if let Some(value) = &config.model_list {
      client = client.with_model_list(value.parse::<ModelListProtocol>().map_err(|_| {
        ApplicationError::config_field(
          "providers.model_list",
          "unknown_protocol",
          "Unknown model list protocol",
        )
      })?);
    }
    if let Some(path) = &config.model_list_path {
      let mut query = crate::protocol::model_list::ModelListQuery::first(
        config.model_list_base_url.as_deref().unwrap_or(&config.base_url),
        path,
      );
      query.unauthenticated = matches!(config.auth, Auth::None);
      client = client.with_model_list_source(query);
    }
    if let Some(value) = &config.account_state {
      client = client.with_account_state(value.parse::<AccountStateProtocol>().map_err(|_| {
        ApplicationError::config_field(
          "providers.account_state",
          "unknown_protocol",
          "Unknown account protocol",
        )
      })?);
    }
    Ok(Self {
      accounts: vec![],
      cooldowns: Default::default(),
      id,
      client,
      config,
      credentials: Arc::new(RwLock::new(credentials)),
    })
  }
  /// Carry token-only renewals to clients retained by active runs. A changed endpoint,
  /// account binding or credential scope starts a separate handle instead.
  pub(crate) fn inherit_credentials(&mut self, previous: &Self) {
    let renewable = self.config.get_renewal().is_some();
    if !renewable && self.accounts.len() <= 1 && previous.accounts.len() <= 1 {
      return;
    }
    for slot in &mut self.accounts {
      if let Some(old) = previous.accounts.iter().find(|old| {
        old.account_id == slot.account_id
          && old.scope == slot.scope
          && (renewable || old.client.get_credentials() == slot.client.get_credentials())
      }) {
        let renewed = slot.credentials.read().unwrap().clone();
        slot.credentials = old.credentials.clone();
        *slot.credentials.write().unwrap() = renewed;
      }
    }
    if let Some(first) = self.accounts.first() {
      self.credentials = first.credentials.clone();
    }
  }
  fn credential_scope(config: &ProviderConfig) -> serde_json::Value {
    let mut value = serde_json::json!(config);
    value.as_object_mut().expect("provider config").retain(|key, _| {
      matches!(
        key.as_str(),
        "preset"
          | "enabled"
          | "protocol"
          | "base_url"
          | "path"
          | "auth"
          | "api_key_env"
          | "credentials"
          | "credentials_env"
          | "headers"
      )
    });
    value
  }
  pub(super) fn renew_account(
    &mut self,
    id: &str,
    account: &super::accounts::AccountConfig,
    renewed: &Credentials,
  ) {
    let mut scoped = self.config.clone();
    account.apply(&mut scoped);
    if let Some(slot) = self.accounts.iter_mut().find(|s| s.account_id == id) {
      slot.client = slot.client.clone().with_credentials(renewed.clone());
      slot.scope = Self::credential_scope(&scoped);
    }
    if let Some(first) = self.accounts.first().filter(|s| s.account_id == id) {
      self.config = scoped;
      self.client = first.client.clone();
    }
  }
  /// Public model-service metadata without credentials or secret headers.
  pub fn describe(&self) -> serde_json::Value {
    // Static headers may contain credentials too. Never serialize provider config to HTTP.
    let preset = self.config.preset.as_deref().and_then(presets::provider_metadata);
    serde_json::json!({"id":self.id,"credential_ids":self.config.effective_credential_ids(),"display_name":self.config.display_name,"preset":self.config.preset,"enabled":self.config.enabled,
      "brand":preset.map(|p|&p["provider"]),"reasoning_efforts":preset.map(|p|&p["reasoning_efforts"]),
      "max_output_tokens":preset.map(|p|&p["max_output_tokens"]),"protocol":self.config.protocol,"base_url":self.config.base_url,
      "resources":self.config.resources,"incremental":self.config.incremental,"token_count":self.config.token_count,"compaction":self.config.compaction,
      "model_list":self.config.model_list,"account_state":self.config.account_state,"models":self.config.models})
  }
}
impl Provider {
  pub(super) fn configured(
    id: &str,
    config: &ProviderConfig,
    all: &super::config::Config,
    cooldowns: Arc<super::account_pool::CooldownTable>,
  ) -> Result<Self, ApplicationError> {
    let mut primary = Self::build(id.into(), all.resolve_provider(config)?, &all.proxy)?;
    primary.cooldowns = cooldowns;
    for (i, key) in config.effective_credential_ids().into_iter().enumerate() {
      let account = &all.accounts[key]; // validated by resolve_provider
      let mut scoped = config.clone();
      account.apply(&mut scoped);
      let scope = Self::credential_scope(&scoped);
      let (client, credentials) = if i == 0 {
        (primary.client.clone(), primary.credentials.clone())
      } else {
        let p = Self::build(id.into(), scoped, &all.proxy)?;
        (p.client, p.credentials)
      };
      primary.accounts.push(ProviderAccount {
        account_id: key.into(),
        name: if account.name.is_empty() { key.into() } else { account.name.clone() },
        client,
        credentials,
        scope,
      });
    }
    Ok(primary)
  }
}
/// Build separate transports and caches for each configured account.
pub fn build_all(
  config: &super::config::Config,
  cooldowns: Arc<super::account_pool::CooldownTable>,
  management: &Arc<ManagementStore>,
  tasks: &TaskTracker,
) -> Result<Providers, ApplicationError> {
  let mut providers = Providers::new();
  for (id, p) in &config.providers {
    let mut provider = Provider::configured(id, p, config, cooldowns.clone())?;
    let sampled = |c: &ModelClient| {
      sampling::with_stream_sampling(c, management.clone(), tasks.clone(), id.clone(), None)
    };
    for slot in &mut provider.accounts {
      slot.client = sampled(&slot.client);
    }
    provider.client =
      provider.accounts.first().map_or_else(|| sampled(&provider.client), |s| s.client.clone());
    providers.insert(id.clone(), Arc::new(provider));
  }
  Ok(providers)
}
