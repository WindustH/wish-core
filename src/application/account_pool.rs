//! Shared quota deadlines; session affinity is separate and never changes the order in config.
use super::provider::Provider;
use crate::protocol::error::{AccountFailure, Error};
use crate::utils::time::Timestamp;
use serde::Serialize;
use std::{
  collections::{BTreeMap, BTreeSet},
  future::Future,
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};

#[derive(Clone, Ord, PartialOrd, Eq, PartialEq)]
enum Scope {
  Global,
  Model(String),
  Catalog,
  Service(String),
}
#[derive(Clone)]
struct Cooldown {
  until: Instant,
  until_ms: i64,
  reason: AccountFailure,
  consecutive: u32,
}
#[derive(Serialize)]
pub(super) struct CooldownEntry {
  scope: String,
  pub until_ms: i64,
  reason: AccountFailure,
}
#[derive(Default)]
pub struct CooldownTable(Mutex<BTreeMap<(String, Scope), Cooldown>>);
impl CooldownTable {
  fn remaining(&self, id: &str, scope: &Scope) -> Duration {
    let rows = self.0.lock().unwrap();
    let now = Instant::now();
    [Scope::Global, scope.clone()]
      .iter()
      .filter_map(|scope| rows.get(&(id.into(), scope.clone())))
      .map(|c| c.until.saturating_duration_since(now))
      .max()
      .unwrap_or_default()
  }
  fn mark(&self, id: &str, scope: &Scope, reason: AccountFailure, delay: Option<u64>) {
    let scope = match reason {
      AccountFailure::AuthFailed | AccountFailure::RenewalFailed => Scope::Global,
      _ => scope.clone(),
    };
    let now = Instant::now();
    let mut rows = self.0.lock().unwrap();
    // Expired entries no longer block selection. Retain the streak briefly so probing a
    // repeatedly exhausted account escalates, without keeping stale account IDs indefinitely.
    rows.retain(|_, c| now.saturating_duration_since(c.until) < Duration::from_secs(86400));
    let key = (id.into(), scope);
    let old = rows.get(&key);
    let consecutive = old.map_or(1, |c| c.consecutive.saturating_add(1));
    let delay = Duration::from_millis(
      delay
        .unwrap_or([60_000, 300_000, 900_000, 3_600_000][(consecutive - 1).min(3) as usize])
        .clamp(1, 86_400_000),
    );
    let until = old.map_or(now + delay, |c| c.until.max(now + delay));
    rows.insert(
      key,
      Cooldown {
        until,
        until_ms: Timestamp::now().0 as i64 + (until - now).as_millis() as i64,
        reason,
        consecutive,
      },
    );
  }
  fn success(&self, id: &str, subject: &Scope) {
    let now = Instant::now();
    self.0.lock().unwrap().retain(|(account, scope), v| {
      account != id || v.until > now || !(matches!(scope, Scope::Global) || scope == subject)
    });
  }
  pub(super) fn clear_global(&self, id: &str) {
    self.0.lock().unwrap().remove(&(id.into(), Scope::Global));
  }
  pub(super) fn snapshot_account(&self, id: &str) -> Vec<CooldownEntry> {
    self.snapshot(id, false)
  }
  fn snapshot(&self, id: &str, services: bool) -> Vec<CooldownEntry> {
    let now = Instant::now();
    self
      .0
      .lock()
      .unwrap()
      .iter()
      .filter(|((a, scope), c)| {
        a == id && c.until > now && (services || !matches!(scope, Scope::Service(_)))
      })
      .map(|((_, scope), c)| CooldownEntry {
        scope: match scope {
          Scope::Global => "global".into(),
          Scope::Catalog => "model:<catalog>".into(),
          Scope::Model(m) => format!("model:{m}"),
          Scope::Service(s) => s.clone(),
        },
        until_ms: c.until_ms,
        reason: c.reason,
      })
      .collect()
  }
}
/// Shared across model objects created for successive operations on an open session.
#[derive(Clone, Default)]
pub(super) struct Affinity(Arc<Mutex<BTreeMap<String, String>>>);
impl Affinity {
  fn get(&self, key: &str) -> Option<String> {
    self.0.lock().unwrap().get(key).cloned()
  }
  fn set(&self, key: &str, id: &str) {
    self.0.lock().unwrap().insert(key.into(), id.into());
  }
}
struct Route<'a> {
  cooldowns: &'a CooldownTable,
  sticky: &'a Affinity,
  key: String,
  scope: Scope,
  label: &'static str,
}
impl Route<'_> {
  async fn route_accounts<T, F: Future<Output = Result<T, Error>>, S>(
    &self,
    ids: &[&str],
    pooled: bool,
    failover_allowed: bool,
    snapshot: impl Fn(usize) -> S,
    mark: impl Fn(usize, S, AccountFailure, Option<u64>),
    mut call: impl FnMut(usize, bool) -> F,
  ) -> Result<T, Error> {
    if !pooled || !failover_allowed {
      return call(0, false).await;
    }
    if ids.is_empty() {
      return Err(Error::Build(format!("{} account lacks required credentials", self.label)));
    }
    let mut tried = BTreeSet::new();
    let mut last = None;
    loop {
      let mut earliest = Duration::MAX;
      let mut ready = Vec::new();
      for (i, id) in ids.iter().enumerate() {
        let wait = self.cooldowns.remaining(id, &self.scope);
        earliest = earliest.min(wait);
        if wait.is_zero() && !tried.contains(&i) {
          ready.push(i);
        }
      }
      if ready.is_empty() {
        if earliest.is_zero()
          && let Some(e) = last
        {
          return Err(e);
        }
        let ms = earliest.as_millis() as u64;
        return Err(Error::Upstream {
          status: None,
          code: Some("account_pool_cooling_down".into()),
          message: format!(
            "all accounts in {} pool are cooling down; retry after {}s",
            self.label,
            ms.div_ceil(1000).max(1)
          ),
          retry_after_ms: Some(ms),
        });
      }
      let prior = self.sticky.get(&self.key);
      let i = ready.iter().copied().find(|&i| Some(ids[i]) == prior.as_deref()).unwrap_or(ready[0]);
      let before = snapshot(i);
      tried.insert(i);
      match call(i, ready.len() > 1 || matches!(self.scope, Scope::Service(_))).await {
        Ok(value) => {
          self.cooldowns.success(ids[i], &self.scope);
          self.sticky.set(&self.key, ids[i]);
          return Ok(value);
        }
        Err(e) => {
          if let Some(reason) = e.account_failure() {
            mark(i, before, reason, e.get_retry_after_ms());
          } else if !(matches!(self.scope, Scope::Service(_)) && matches!(e, Error::Transport(_))) {
            return Err(e);
          }
          last = Some(e);
        }
      }
    }
  }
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
    let scope = bucket.map_or(Scope::Catalog, |s| Scope::Model(s.into()));
    let route = Route {
      scope: scope.clone(),
      sticky,
      cooldowns: &self.cooldowns,
      key: format!("model:{}", self.id),
      label: "provider",
    };
    let ids = self.accounts.iter().map(|s| s.account_id.as_str()).collect::<Vec<_>>();
    route
      .route_accounts(
        &ids,
        ids.len() > 1,
        true,
        |i| self.accounts[i].credentials.read().unwrap().clone(),
        |i, before, reason, delay| {
          let current = self.accounts[i].credentials.read().unwrap();
          if !matches!(reason, AccountFailure::AuthFailed | AccountFailure::RenewalFailed)
            || *current == before
          {
            self.cooldowns.mark(ids[i], &scope, reason, delay);
          }
        },
        call,
      )
      .await
  }
}
#[derive(Clone)]
pub(crate) struct ExtensionPools {
  cooldowns: Arc<CooldownTable>,
  sticky: Affinity,
}
impl ExtensionPools {
  pub(super) fn new(cooldowns: Arc<CooldownTable>) -> Self {
    Self { cooldowns, sticky: Default::default() }
  }
  /// The closure performs only a read or a pre-submission step. Never enclose a paid POST.
  pub(super) async fn route<'a, T, F: Future<Output = Result<T, Error>>>(
    &self,
    label: &'static str,
    service: &str,
    bucket: String,
    ids: Vec<&'a str>,
    accounts: &'a super::accounts::AccountRegistry,
    ready: impl Fn(&super::accounts::AccountRuntime) -> bool,
    mut call: impl FnMut(Option<(&'a str, &'a super::accounts::AccountRuntime)>, bool) -> F,
  ) -> Result<T, Error> {
    let pooled = ids.len() > 1;
    let slots = ids
      .into_iter()
      .filter_map(|id| {
        accounts
          .get(&format!("account:{id}"))
          .filter(|a| !pooled || ready(a))
          .map(|a| (id, a.as_ref()))
      })
      .collect::<Vec<_>>();
    let ids = slots.iter().map(|s| s.0).collect::<Vec<_>>();
    let scope = Scope::Service(bucket.to_ascii_lowercase());
    let route = Route {
      scope: scope.clone(),
      cooldowns: &self.cooldowns,
      sticky: &self.sticky,
      key: format!("{label}:{service}"),
      label,
    };
    route
      .route_accounts(
        &ids,
        pooled,
        true,
        |_| (),
        |i, (), reason, delay| {
          let valid = slots[i].1.current.read().unwrap();
          if *valid {
            self.cooldowns.mark(ids[i], &scope, reason, delay);
          }
        },
        |i, a| call(slots.get(i).copied(), a),
      )
      .await
  }
  pub(super) fn all_cooling(
    &self,
    ids: Vec<&str>,
    bucket: String,
    accounts: &super::accounts::AccountRegistry,
    ready: impl Fn(&super::accounts::AccountRuntime) -> bool,
  ) -> bool {
    if ids.len() < 2 {
      return false;
    }
    let scope = Scope::Service(bucket.to_ascii_lowercase());
    let mut found = false;
    for id in ids {
      if accounts.get(&format!("account:{id}")).is_some_and(|a| ready(a)) {
        found = true;
        if self.cooldowns.remaining(id, &scope).is_zero() {
          return false;
        }
      }
    }
    found
  }
  pub(super) fn describe(
    &self,
    row: &mut serde_json::Value,
    ids: Vec<&str>,
    bucket: String,
    accounts: &super::accounts::AccountRegistry,
  ) {
    use serde_json::json;
    row["credential_ids"] = json!(ids);
    if ids.len() > 1 {
      let bucket = bucket.to_ascii_lowercase();
      let rows = ids
        .iter()
        .map(|id| {
          let cooldowns = self
            .cooldowns
            .snapshot(id, true)
            .into_iter()
            .filter(|e| e.scope == "global" || e.scope == bucket)
            .collect::<Vec<_>>();
          let name = accounts
            .get(&format!("account:{id}"))
            .map(|a| a.config.name.as_str())
            .filter(|n| !n.is_empty())
            .unwrap_or(id);
          let until = cooldowns.iter().map(|e| e.until_ms).max();
          json!({"account_id":id,"name":name,"cooldown_until":until,"cooldowns":cooldowns})
        })
        .collect::<Vec<_>>();
      row["accounts"] = json!(rows);
    }
  }
}
