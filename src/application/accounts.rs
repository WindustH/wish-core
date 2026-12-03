//! Shared account material. Services refer to an account; only accounts own renewable secrets.
use super::{config::Config, error::ApplicationError, presets, provider::ProviderConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// Keep legacy single bindings and ordered pools mutually exclusive in every extension family.
macro_rules! binding {
  ($ty:ty, $label:literal) => {
    impl $ty {
      fn single_binding(&self) -> Option<&str> {
        self.credential_id.as_deref()
      }
      pub fn effective_credential_ids(&self) -> Vec<&str> {
        if self.credential_ids.is_empty() {
          self.single_binding().into_iter().collect()
        } else {
          self.credential_ids.iter().map(String::as_str).collect()
        }
      }
      pub(crate) fn ready_account(
        &self,
        accounts: &crate::application::accounts::AccountRegistry,
        ready: impl Fn(&crate::protocol::endpoint::Credentials) -> bool,
      ) -> bool {
        self.effective_credential_ids().iter().any(|id| {
          accounts.get(&format!("account:{id}")).is_some_and(|a| ready(a.client.get_credentials()))
        })
      }
      pub fn uses_account(&self, id: &str) -> bool {
        self.single_binding() == Some(id) || self.credential_ids.iter().any(|s| s == id)
      }
      pub(crate) fn validate_binding(
        &self,
        accounts: &std::collections::BTreeMap<String, crate::application::accounts::AccountConfig>,
      ) -> Result<Vec<&str>, crate::application::error::ApplicationError> {
        use crate::application::error::ApplicationError;
        if self.single_binding().is_some() && !self.credential_ids.is_empty() {
          return Err(
            ApplicationError::invalid(concat!(
              $label,
              " cannot set both credential_id and credential_ids"
            ))
            .with_code("account.binding_conflict"),
          );
        }
        let ids = self.effective_credential_ids();
        let mut seen = std::collections::BTreeSet::new();
        let mut first = None;
        for id in &ids {
          if !seen.insert(id) {
            return Err(
              ApplicationError::invalid(concat!(
                $label,
                " credential_ids cannot contain duplicate accounts"
              ))
              .with_code("account.pool_duplicate"),
            );
          }
          let account = accounts
            .get(*id)
            .ok_or_else(|| ApplicationError::invalid(format!("unknown account {id}")))?;
          if first.is_some_and(|p| p != &account.preset) {
            return Err(
              ApplicationError::invalid(concat!(
                $label,
                " pooled accounts must share the same preset"
              ))
              .with_code("account.pool_incompatible"),
            );
          }
          first = Some(&account.preset);
        }
        Ok(ids)
      }
    }
  };
}
pub(crate) use binding;
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AccountConfig {
  pub name: String,
  pub preset: Option<String>,
  pub api_key: Option<String>,
  pub api_key_env: Option<String>,
  pub refresh_token: Option<String>,
  pub expires_at: Option<u64>,
  pub credentials: BTreeMap<String, String>,
  pub credentials_env: BTreeMap<String, String>,
  /// Network policy used only for signing in and renewing this account.
  #[serde(default = "super::config::yes")]
  pub proxy_enabled: bool,
}
impl Default for AccountConfig {
  fn default() -> Self {
    Self {
      name: String::new(),
      preset: None,
      api_key: None,
      api_key_env: None,
      refresh_token: None,
      expires_at: None,
      credentials: BTreeMap::new(),
      credentials_env: BTreeMap::new(),
      proxy_enabled: true,
    }
  }
}
impl AccountConfig {
  pub fn apply(&self, provider: &mut ProviderConfig) {
    provider.api_key = self.api_key.clone();
    provider.api_key_env = self.api_key_env.clone();
    provider.refresh_token = self.refresh_token.clone();
    provider.expires_at = self.expires_at;
    provider.credentials = self.credentials.clone();
    provider.credentials_env = self.credentials_env.clone();
  }
  pub fn is_codex(&self) -> bool {
    self.preset.as_deref() == Some("openai_codex")
  }
  pub fn is_copilot(&self) -> bool {
    self.preset.as_deref() == Some("github_copilot")
  }
  pub fn get_renewal(&self) -> Option<crate::protocol::endpoint::CredentialRenewal> {
    super::presets::renewal(self.preset.as_deref())
  }
}
impl Config {
  /// Canonicalize legacy inline secrets without changing service IDs. Explicit shared references
  /// always win; old clients may update their account through the legacy service secret fields.
  pub fn migrate_accounts(&mut self) -> Result<(), ApplicationError> {
    for (id, provider) in &mut self.providers {
      if provider.credential_id.is_some() && !provider.credential_ids.is_empty() {
        return Err(
          ApplicationError::invalid("provider cannot set both credential_id and credential_ids")
            .with_code("account.binding_conflict"),
        );
      }
      let has_material = provider.api_key.is_some()
        || provider.api_key_env.is_some()
        || provider.refresh_token.is_some()
        || !provider.credentials.is_empty()
        || !provider.credentials_env.is_empty();
      if provider.credential_id.is_none()
        && provider.credential_ids.is_empty()
        && (has_material || provider.get_renewal().is_some())
      {
        let mut account_id = format!("model-{id}");
        while self.accounts.contains_key(&account_id) {
          account_id.push('_');
        }
        provider.credential_id = Some(account_id.clone());
        self.accounts.insert(
          account_id,
          AccountConfig {
            name: provider.display_name.clone().unwrap_or_else(|| id.clone()),
            preset: provider.preset.clone(),
            proxy_enabled: provider.proxy_enabled,
            ..Default::default()
          },
        );
      }
      if let Some(account_id) = &provider.credential_id {
        let account = self
          .accounts
          .get_mut(account_id)
          .ok_or_else(|| ApplicationError::invalid(format!("unknown account {account_id}")))?;
        if has_material {
          if provider.api_key.is_some() || provider.api_key_env.is_some() {
            account.api_key = provider.api_key.take();
            account.api_key_env = provider.api_key_env.take();
          }
          if provider.refresh_token.is_some() {
            account.refresh_token = provider.refresh_token.take();
          }
          if provider.expires_at.is_some() {
            account.expires_at = provider.expires_at.take();
          }
          account.credentials.append(&mut provider.credentials);
          account.credentials_env.append(&mut provider.credentials_env);
        }
      }
    }
    for (id, service) in &mut self.search.providers {
      service.validate_coding_overrides()?;
      if !service.credential_ids.is_empty() {
        service.validate_binding(&self.accounts)?;
        if service.api_key.is_some()
          || service.api_key_env.is_some()
          || service.auth_provider.is_some()
        {
          return Err(ApplicationError::invalid(
            "pooled search provider takes no inline credentials",
          ));
        }
        continue;
      }
      if let Some(lender) = service.auth_provider.take() {
        let spec = presets::find_search(&service.preset).ok_or_else(|| {
          ApplicationError::config_field(
            "search.preset",
            "not_found",
            "Unknown search provider preset",
          )
        })?;
        let lenders =
          spec["borrows_from"].as_array().filter(|v| !v.is_empty()).ok_or_else(|| {
            ApplicationError::config_field(
              "search.auth_provider",
              "not_supported",
              "This search preset has no account to borrow",
            )
          })?;
        if service.api_key.is_some() || service.api_key_env.is_some() {
          return Err(ApplicationError::config_field(
            "search.api_key",
            "borrowed_account",
            "A search provider with a borrowed account takes no key of its own",
          ));
        }
        let provider = self.providers.get(&lender).ok_or_else(|| {
          ApplicationError::config_field(
            "search.auth_provider",
            "not_found",
            "Search provider borrows a missing account",
          )
        })?;
        if !lenders.iter().any(|v| v.as_str() == provider.preset.as_deref()) {
          return Err(ApplicationError::config_field(
            "search.auth_provider",
            "incompatible",
            "Search provider cannot borrow that account",
          ));
        }
        service.credential_id =
          provider.effective_credential_ids().first().map(|id| (*id).to_owned());
        service.proxy_enabled = provider.proxy_enabled;
        if service.base_url.is_none()
          && let Some(preset) = presets::find_search(&service.preset)
        {
          service.base_url = provider
            .preset
            .as_deref()
            .and_then(|p| preset["base_url_by_lender"][p].as_str())
            .map(str::to_owned)
            .or_else(|| {
              (preset["base_url_from_provider"] == true).then(|| provider.base_url.clone())
            });
        }
      }
      if service.credential_id.is_none()
        && (service.api_key.is_some() || service.api_key_env.is_some())
      {
        let mut account_id = format!("search-{id}");
        while self.accounts.contains_key(&account_id) {
          account_id.push('_');
        }
        self.accounts.insert(
          account_id.clone(),
          AccountConfig {
            name: id.clone(),
            api_key: service.api_key.take(),
            api_key_env: service.api_key_env.take(),
            proxy_enabled: service.proxy_enabled,
            ..Default::default()
          },
        );
        service.credential_id = Some(account_id);
      }
      if let Some(id) = &service.credential_id {
        let account = self
          .accounts
          .get_mut(id)
          .ok_or_else(|| ApplicationError::invalid(format!("unknown account {id}")))?;
        if service.api_key.is_some() || service.api_key_env.is_some() {
          account.api_key = service.api_key.take();
          account.api_key_env = service.api_key_env.take();
        }
      }
    }
    Ok(())
  }
  pub fn resolve_provider(
    &self,
    provider: &ProviderConfig,
  ) -> Result<ProviderConfig, ApplicationError> {
    let mut result = provider.clone();
    self.validate_provider_accounts(provider)?;
    if let Some(id) = provider.effective_credential_ids().first() {
      self.accounts[*id].apply(&mut result);
    }
    Ok(result)
  }
  pub(super) fn validate_provider_accounts(
    &self,
    provider: &ProviderConfig,
  ) -> Result<(), ApplicationError> {
    if provider.credential_id.is_some() && !provider.credential_ids.is_empty() {
      return Err(
        ApplicationError::invalid("provider cannot set both credential_id and credential_ids")
          .with_code("account.binding_conflict"),
      );
    }
    let ids = provider.effective_credential_ids();
    let mut seen = std::collections::BTreeSet::new();
    let mut first = None;
    for id in &ids {
      if !seen.insert(id) {
        return Err(
          ApplicationError::invalid("provider credential_ids cannot contain duplicate accounts")
            .with_code("account.pool_duplicate"),
        );
      }
      let account = self
        .accounts
        .get(*id)
        .ok_or_else(|| ApplicationError::invalid(format!("unknown account {id}")))?;
      if provider.get_renewal().is_some() && account.preset != provider.preset {
        return Err(ApplicationError::invalid(
          "subscription account is incompatible with model service",
        ));
      }
      if ids.len() > 1
        && (first.is_some_and(|p| p != &account.preset)
          || provider.preset.is_some() && provider.preset != account.preset)
      {
        return Err(
          ApplicationError::invalid("pooled accounts must share the same preset")
            .with_code("account.pool_incompatible"),
        );
      }
      first = Some(&account.preset);
    }
    Ok(())
  }
  pub fn build_accounts(&self) -> Result<AccountRegistry, ApplicationError> {
    self
      .accounts
      .iter()
      .map(|(id, config)| {
        let in_use =
          self.providers.values().any(|service| service.enabled && service.uses_account(id))
            || self
              .search
              .providers
              .values()
              .any(|service| service.enabled && service.uses_account(id))
            || self
              .fetch
              .providers
              .values()
              .any(|service| service.enabled && service.uses_account(id))
            || self.image_generation.providers.values().any(|s| s.enabled && s.uses_account(id))
            || [&self.video_generation, &self.audio_generation, &self.audio_transcription]
              .iter()
              .any(|group| group.providers.values().any(|s| s.enabled && s.uses_account(id)));
        let environment_ready = config
          .api_key_env
          .iter()
          .chain(config.credentials_env.values())
          .all(|name| std::env::var(name).is_ok());
        let key = format!("account:{id}");
        Ok((
          key.clone(),
          std::sync::Arc::new(AccountRuntime::build(
            key,
            config.clone(),
            in_use || environment_ready,
            &self.proxy,
          )?),
        ))
      })
      .collect()
  }
  pub fn resolved_search(&self) -> Result<super::search::SearchConfig, ApplicationError> {
    let mut search = self.search.clone();
    for provider in search.providers.values_mut() {
      provider.validate_coding_overrides()?;
      let ids = provider.validate_binding(&self.accounts)?;
      if let Some(region) = crate::extensions::package::CodingRegion::for_search(&provider.preset) {
        super::coding_plan::validate_binding(region, &ids, &self.accounts)?;
      }
      if let Some(id) = ids.first().map(|id| id.to_string()) {
        let account = self
          .accounts
          .get(&id)
          .ok_or_else(|| ApplicationError::invalid(format!("unknown account {id}")))?;
        let preset = presets::find_search(&provider.preset).ok_or_else(|| {
          ApplicationError::config_field(
            "search.preset",
            "not_found",
            "Unknown search provider preset",
          )
        })?;
        if !provider.credential_ids.is_empty()
          && preset["key"] == "required"
          && ids.iter().any(|id| {
            let a = &self.accounts[*id];
            a.api_key.is_none() && a.api_key_env.is_none()
          })
        {
          return Err(ApplicationError::config_field(
            "search.api_key",
            "required",
            "Search provider needs an API key",
          ));
        }
        if preset["borrows_from"].as_array().is_some_and(|a| !a.is_empty()) {
          provider.auth_provider = Some(format!("account:{id}"));
        } else {
          provider.api_key = account.api_key.clone();
          provider.api_key_env = account.api_key_env.clone();
        }
      }
    }
    Ok(search)
  }
}

/// Credentials and renewal state shared by services; no model endpoint or model protocol.
#[derive(Clone)]
pub struct AccountRuntime {
  pub(super) current: std::sync::Arc<std::sync::RwLock<bool>>,
  pub id: String,
  pub config: AccountConfig,
  pub enabled: bool,
  pub client: crate::client::account::AccountClient<crate::transport::ReqwestTransport>,
  pub service_base_url: Option<String>,
}
pub type AccountRegistry = BTreeMap<String, std::sync::Arc<AccountRuntime>>;
impl AccountRuntime {
  pub fn build(
    id: String,
    config: AccountConfig,
    enabled: bool,
    proxy: &super::config::ProxyConfig,
  ) -> Result<Self, ApplicationError> {
    use crate::protocol::endpoint::{CredentialField, Credentials};
    let mut credentials = Credentials::default();
    if enabled {
      credentials.api_key = match &config.api_key_env {
        Some(name) => super::identity::read_secret(name)?,
        None => config.api_key.clone().unwrap_or_default(),
      };
      credentials.refresh_token = config.refresh_token.clone();
      credentials.expires_at = config.expires_at;
    }
    let mut fields = config.credentials.clone();
    if enabled {
      for (field, name) in &config.credentials_env {
        fields.insert(field.clone(), super::identity::read_secret(name)?);
      }
    }
    for (field, value) in fields {
      match CredentialField::from_name(&field) {
        Some(field) if field != CredentialField::ApiKey => credentials.set_field(field, value),
        _ => {
          return Err(ApplicationError::config_field(
            "accounts.credentials",
            "unknown_field",
            "Unknown account credential field",
          ));
        }
      }
    }
    let transport = crate::transport::ReqwestTransport::new(
      Default::default(),
      proxy.policy(config.proxy_enabled),
    )?;
    let client =
      crate::client::account::AccountClient::new(transport, credentials, config.get_renewal());
    let service_base_url = config
      .preset
      .as_deref()
      .and_then(presets::find_provider)
      .and_then(|preset| preset["variants"].as_object())
      .and_then(|variants| variants.values().next())
      .and_then(|variant| variant["base_url"].as_str())
      .map(str::to_owned);
    Ok(Self {
      current: std::sync::Arc::new(std::sync::RwLock::new(true)),
      id,
      config,
      enabled,
      client,
      service_base_url,
    })
  }
  pub fn get_user_agent(&self) -> Option<String> {
    self.config.is_codex().then(|| super::provider::CODEX_USER_AGENT.to_owned())
  }
}
