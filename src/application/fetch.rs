//! Independent webpage-reading services, sharing account credentials with other services.
pub(crate) mod reader;
use super::{
  accounts::AccountConfig,
  accounts::{AccountRegistry, AccountRuntime},
  config::ProxyConfig,
  error::ApplicationError,
};
use crate::extension_host::fetch::{FetchProtocol, FetchRequest};
use crate::{
  client::RetryObserver,
  extensions::{package::CodingRegion as Region, shared::read::ReadClient},
  protocol::{
    attempt::Limits,
    endpoint::{AuthScheme, Endpoint},
    error::{Error, mcp_read::Diagnostic},
  },
  transport::ReqwestTransport,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
  collections::BTreeMap,
  sync::{Arc, RwLock},
  time::Duration,
};
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct FetchConfig {
  pub order: Vec<String>,
  pub providers: BTreeMap<String, FetchProvider>,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FetchProvider {
  pub preset: String,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub credential_id: Option<String>,
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub credential_ids: Vec<String>,
  #[serde(default)]
  pub base_url: Option<String>,
  #[serde(default = "super::config::yes")]
  pub enabled: bool,
  #[serde(default = "super::config::yes")]
  pub proxy_enabled: bool,
  #[serde(default)]
  pub headers: BTreeMap<String, String>,
}
crate::application::accounts::binding!(FetchProvider, "fetch provider");

use crate::application::fetch::reader::FetchPage;
pub fn presets() -> Value {
  super::presets::fetch_presets().clone()
}
fn preset(id: &str) -> Result<&'static Value, ApplicationError> {
  super::presets::find_fetch(id)
    .ok_or_else(|| ApplicationError::invalid(format!("unknown fetch preset `{id}`")))
}
impl FetchConfig {
  pub fn validate(
    &self,
    accounts: &BTreeMap<String, AccountConfig>,
  ) -> Result<(), ApplicationError> {
    let mut seen = std::collections::HashSet::new();
    for id in &self.order {
      if !self.providers.contains_key(id) || !seen.insert(id) {
        return Err(ApplicationError::invalid("invalid fetch provider order"));
      }
    }
    for p in self.providers.values() {
      let spec = preset(&p.preset)?;
      let ids = p.validate_binding(accounts)?;
      if let Some(region) = Region::for_fetch(&p.preset) {
        if p.base_url.is_some() || !p.headers.is_empty() {
          return Err(ApplicationError::invalid(
            "Coding Plan fetch has a fixed endpoint and takes no custom headers",
          ));
        }
        super::coding_plan::validate_binding(region, &ids, accounts)?;
        continue;
      }
      if spec["key"] == "required" && ids.is_empty() {
        return Err(ApplicationError::invalid("fetch provider requires an account"));
      }
      if let Some(required) = spec["account_preset"].as_str()
        && (ids.is_empty()
          || ids.iter().any(|id| accounts[*id].preset.as_deref() != Some(required)))
      {
        return Err(ApplicationError::invalid("incompatible fetch account"));
      }
      Endpoint::new(
        p.base_url.as_deref().unwrap_or(spec["base_url"].as_str().unwrap()),
        spec["path"].as_str().unwrap(),
        AuthScheme::None,
      )?;
    }
    Ok(())
  }
}
struct BuiltProvider {
  config: FetchProvider,
  backend: Backend,
  requires_key: bool,
}
enum Backend {
  Rest(FetchProtocol, ReqwestTransport),
  CodingPlan(Region, crate::mcp::read::Client),
}
impl BuiltProvider {
  fn coding_plan(&self) -> bool {
    matches!(self.backend, Backend::CodingPlan(..))
  }
  fn ready(&self, a: &AccountRuntime) -> bool {
    match self.backend {
      Backend::CodingPlan(region, _) => super::coding_plan::ready(region, a),
      Backend::Rest(..) => !self.requires_key || !a.client.get_api_key().is_empty(),
    }
  }
}
struct State {
  order: Vec<String>,
  providers: BTreeMap<String, BuiltProvider>,
}
/// Built before persisting configuration; applying it cannot fail midway through a save.
pub struct PreparedFetch(State);
pub struct FetchHub {
  pub(super) pools: crate::application::account_pool::ExtensionPools,
  state: RwLock<Arc<State>>,
}
// Keep the runtime tool's existing string errors while letting Check expose only typed metadata.
struct FetchFailure {
  message: String,
  mcp_read: Option<Diagnostic>,
}
impl From<String> for FetchFailure {
  fn from(message: String) -> Self {
    Self { message, mcp_read: None }
  }
}
impl From<&str> for FetchFailure {
  fn from(message: &str) -> Self {
    message.to_owned().into()
  }
}

impl FetchHub {
  pub fn new(
    config: FetchConfig,
    proxy: ProxyConfig,
    pools: crate::application::account_pool::ExtensionPools,
  ) -> Result<Self, ApplicationError> {
    Ok(Self { pools, state: RwLock::new(Arc::new(Self::prepare(&config, &proxy)?.0)) })
  }
  pub fn prepare(
    config: &FetchConfig,
    proxy: &ProxyConfig,
  ) -> Result<PreparedFetch, ApplicationError> {
    let mut providers = BTreeMap::new();
    for (id, config) in &config.providers {
      let spec = preset(&config.preset)?;
      let backend = if let Some(region) = Region::for_fetch(&config.preset) {
        Backend::CodingPlan(
          region,
          crate::mcp::read::Client::new(proxy.policy(config.proxy_enabled))?,
        )
      } else {
        let transport = ReqwestTransport::new(
          Limits {
            max_response_bytes: 8 * 1024 * 1024,
            total: Duration::from_secs(60),
            first_byte: Duration::from_secs(30),
            ..Default::default()
          },
          proxy.policy(config.proxy_enabled),
        )?;
        Backend::Rest(spec["protocol"].as_str().unwrap().parse()?, transport)
      };
      providers.insert(
        id.clone(),
        BuiltProvider { config: config.clone(), backend, requires_key: spec["key"] == "required" },
      );
    }
    Ok(PreparedFetch(State { order: config.order.clone(), providers }))
  }
  pub fn apply(&self, prepared: PreparedFetch) {
    *self.state.write().unwrap() = Arc::new(prepared.0);
  }
  pub fn available(&self) -> bool {
    let state = self.state.read().unwrap();
    state.order.iter().any(|id| state.providers.get(id).is_some_and(|p| p.config.enabled))
  }
  pub fn describe(&self, accounts: &AccountRegistry) -> Value {
    let state = self.state.read().unwrap();
    let providers = state
      .providers
      .iter()
      .map(|(id, b)| {
        let p = &b.config;
        let mut row =
          json!({"id":id,"preset":p.preset,"enabled":p.enabled,"credential_id":p.credential_id});
        self.pools.describe(
          &mut row,
          p.effective_credential_ids(),
          format!("fetch:{}", p.preset),
          accounts,
        );
        row
      })
      .collect::<Vec<_>>();
    let available =
      state.order.iter().any(|id| state.providers.get(id).is_some_and(|p| p.config.enabled));
    json!({"providers":providers,"available":available})
  }
  pub(super) fn pool_cooling(&self, id: &str, accounts: &AccountRegistry) -> bool {
    let state = self.state.read().unwrap();
    state.providers.get(id).is_some_and(|built| {
      self.pools.all_cooling(
        built.config.effective_credential_ids(),
        format!("fetch:{}", built.config.preset),
        accounts,
        |a| built.ready(a),
      )
    })
  }
  pub fn provider_catalog(&self, accounts: &AccountRegistry) -> crate::tool::providers::Catalog {
    let state = self.state.read().unwrap();
    crate::tool::providers::Catalog {
      default_order: state.order.clone(),
      failure_policy: "try_in_order_unless_provider_is_explicit",
      providers: state
        .providers
        .iter()
        .map(|(id, built)| {
          let ready = if built.coding_plan() {
            built
              .config
              .effective_credential_ids()
              .iter()
              .any(|id| accounts.get(&format!("account:{id}")).is_some_and(|a| built.ready(a)))
          } else {
            built.config.ready_account(accounts, |c| !c.api_key.is_empty())
          };
          crate::tool::providers::Provider {
            id: id.clone(),
            name: preset(&built.config.preset)
              .ok()
              .and_then(|p| p["name"].as_str())
              .unwrap_or(id)
              .into(),
            preset: built.config.preset.clone(),
            kind: None,
            model: None,
            reference_images: None,
            mask_editing: None,
            markup_editing: None,
            image_required: None,
            image_options: None,
            precise_references: None,
            video: None,
            enabled: built.config.enabled,
            available: built.config.enabled && (!built.requires_key || ready),
          }
        })
        .collect(),
    }
  }
  pub async fn fetch(
    &self,
    url: &str,
    refresh: bool,
    conversation: &str,
    accounts: &AccountRegistry,
    observer: Option<RetryObserver>,
    only: Option<&str>,
  ) -> Result<FetchPage, String> {
    self
      .fetch_with_budget(url, refresh, conversation, accounts, observer, only)
      .await
      .map_err(|error| error.message)
  }
  pub(super) async fn check(
    &self,
    id: &str,
    accounts: &AccountRegistry,
  ) -> Result<FetchPage, ApplicationError> {
    self
      .fetch_with_budget(
        "https://example.com",
        false,
        &uuid::Uuid::new_v4().to_string(),
        accounts,
        None,
        Some(id),
      )
      .await
      .map_err(|failure| {
        let mut error =
          ApplicationError::invalid("The configured fetch provider could not complete the check")
            .with_code("fetch.check_failed");
        error.details = failure.mcp_read.map(|diagnostic| json!({"mcp_read":diagnostic}));
        error
      })
  }
  async fn fetch_with_budget(
    &self,
    url: &str,
    refresh: bool,
    conversation: &str,
    accounts: &AccountRegistry,
    observer: Option<RetryObserver>,
    only: Option<&str>,
  ) -> Result<FetchPage, FetchFailure> {
    crate::extensions::shared::read_budget::run(self.fetch_inner(
      url,
      refresh,
      conversation,
      accounts,
      observer,
      only,
    ))
    .await?
  }
  async fn fetch_inner(
    &self,
    url: &str,
    refresh: bool,
    conversation: &str,
    accounts: &AccountRegistry,
    observer: Option<RetryObserver>,
    only: Option<&str>,
  ) -> Result<FetchPage, FetchFailure> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "invalid URL")?;
    if !matches!(parsed.scheme(), "http" | "https")
      || parsed.host_str().is_none()
      || !parsed.username().is_empty()
      || parsed.password().is_some()
    {
      return Err("URL must use HTTP/HTTPS without embedded credentials".into());
    }
    let state = self.state.read().unwrap().clone();
    if let Some(id) = only {
      match state.providers.get(id) {
        None => return Err(format!("unknown fetch provider `{id}`").into()),
        Some(provider) if !provider.config.enabled => {
          return Err(format!("fetch provider `{id}` is disabled").into());
        }
        _ => {}
      }
    }
    let order = only.map(|id| vec![id.to_owned()]).unwrap_or_else(|| state.order.clone());
    let mut failures = Vec::new();
    let mut mcp_read = None;
    for id in order {
      let Some(service) = state.providers.get(&id).filter(|p| p.config.enabled) else { continue };
      match self
        .pools
        .route(
          ("fetch", &id, !service.coding_plan()),
          format!("fetch:{}", service.config.preset),
          service.config.effective_credential_ids(),
          accounts,
          |a| service.ready(a),
          |slot, pooled| {
            read(service, slot.map(|s| s.1), url, refresh, conversation, observer.clone(), pooled)
          },
        )
        .await
      {
        Ok((title, content)) if !content.trim().is_empty() => {
          return Ok(FetchPage {
            url: url.into(),
            title,
            content,
            provider: id,
            fetched_at: crate::utils::time::unix_seconds(),
          });
        }
        Ok(_) => failures.push(format!("{id}: empty page")),
        Err(error) => {
          if let Error::McpRead(diagnostic) = &error {
            mcp_read = Some(*diagnostic);
          }
          failures.push(format!("{id}: {error}"));
        }
      }
      if service.coding_plan() {
        break;
      }
    }
    Err(FetchFailure {
      message: if failures.is_empty() {
        "no enabled web fetch provider".into()
      } else {
        failures.join("; ")
      },
      mcp_read,
    })
  }
}
async fn read(
  service: &BuiltProvider,
  account: Option<&AccountRuntime>,
  url: &str,
  refresh: bool,
  conversation: &str,
  observer: Option<RetryObserver>,
  pooled: bool,
) -> Result<(String, String), crate::protocol::error::Error> {
  let (protocol, transport) = match &service.backend {
    Backend::CodingPlan(region, client) => {
      let key = super::coding_plan::key(*region, account)?;
      return region.fetch(client, key, url, refresh).await;
    }
    Backend::Rest(protocol, transport) => (*protocol, transport),
  };
  let p = &service.config;
  let credentials = account.map(|a| a.client.get_credentials().clone()).unwrap_or_default();
  if service.requires_key && credentials.api_key.is_empty() {
    return Err(crate::protocol::error::Error::Build(
      "fetch account has no API key or active login".into(),
    ));
  }
  let mut headers: Vec<(String, String)> =
    p.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
  let user_agent = account.and_then(|a| a.get_user_agent());
  headers.push((
    "user-agent".into(),
    user_agent.as_deref().unwrap_or(super::identity::WISH_USER_AGENT).into(),
  ));
  let request =
    FetchRequest { url: url.into(), refresh, conversation: Some(conversation.into()), model: None };
  let client = ReadClient::new(
    transport.clone(),
    credentials,
    crate::utils::retry::RetryPolicy::auxiliary(),
    observer,
  );
  let page =
    client.pooled(pooled).fetch(protocol, &request, p.base_url.as_deref(), &headers).await?;
  Ok((page.title, page.content))
}
