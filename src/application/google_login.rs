//! Antigravity enrollment after a Google browser grant. A Cloud Code project is optional
//! for consumer accounts; this layer owns the bounded onboarding wait and cancellation.
use crate::application::error::ApplicationError;
use crate::protocol::{
  attempt::Transport,
  endpoint::{Credentials, antigravity},
  error::Error,
};
use serde_json::Value;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub async fn enroll<T: Transport>(
  transport: &T,
  credentials: &Credentials,
  end: &CancellationToken,
) -> Result<Option<String>, ApplicationError> {
  tokio::select! {
    biased;
    _ = end.cancelled() => Err(ApplicationError::conflict("Google login was cancelled").with_code("login.attempt_replaced")),
    result = tokio::time::timeout(Duration::from_secs(60), provision(transport, credentials)) =>
      result.unwrap_or_else(|_| Err(enrollment_timeout())),
  }
}

async fn provision<T: Transport>(
  transport: &T,
  credentials: &Credentials,
) -> Result<Option<String>, ApplicationError> {
  let loaded = antigravity::load(transport, credentials).await.map_err(enrollment_failed)?;
  let configured = credentials.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
  if let Some(project) = antigravity::project(&loaded) {
    return Ok(Some(project));
  }
  // agy accepts an enrolled account without a project. Do not onboard it again.
  if loaded.get("currentTier").is_some_and(|tier| tier.is_object()) {
    return Ok(configured.map(str::to_owned));
  }
  let tiers = loaded.get("allowedTiers").and_then(Value::as_array);
  // Antigravity's consumer enrollment uses free-tier even if it is not marked default.
  let tier = tiers.and_then(|tiers| {
    tiers
      .iter()
      .find(|tier| matches!(tier["id"].as_str(), Some("free-tier" | "FREE")))
      .or_else(|| tiers.iter().find(|tier| tier["isDefault"] == true))
  });
  if tier.is_none()
    && loaded.get("ineligibleTiers").and_then(Value::as_array).is_some_and(|v| !v.is_empty())
  {
    return Err(ineligible());
  }
  let tier_id =
    tier.and_then(|tier| tier["id"].as_str()).filter(|id| !id.is_empty()).unwrap_or("free-tier");
  if tier.is_some_and(|tier| tier["userDefinedCloudaicompanionProject"] == true)
    && configured.is_none()
  {
    return Err(ApplicationError::invalid(
      "Google requires your own Cloud project for this tier; enter its project ID in the account's project field and sign in again",
    ).with_code("login.project_required"));
  }
  let mut reply =
    antigravity::onboard(transport, credentials, tier_id).await.map_err(enrollment_failed)?;
  let name = reply.get("name").and_then(Value::as_str).map(str::to_owned);
  for attempt in 0..=20 {
    if reply["done"] == true {
      if let Some(project) = reply.get("response").and_then(antigravity::project) {
        return Ok(Some(project));
      }
      // Refresh account state after enrollment, as agy does. A successful operation
      // with no project is normal: credentials and subsequent requests remain usable.
      let reloaded = antigravity::load(transport, credentials).await.map_err(enrollment_failed)?;
      if reloaded.get("currentTier").is_none_or(|tier| !tier.is_object())
        && reloaded.get("ineligibleTiers").and_then(Value::as_array).is_some_and(|v| !v.is_empty())
      {
        return Err(ineligible());
      }
      return Ok(antigravity::project(&reloaded).or_else(|| configured.map(str::to_owned)));
    }
    if attempt == 20 {
      break;
    }
    let name = name.as_deref().filter(|name| !name.is_empty()).ok_or_else(|| {
      ApplicationError::invalid("Google account setup returned neither a completed operation nor an operation name; try signing in again").with_code("login.enrollment_failed")
    })?;
    tokio::time::sleep(Duration::from_secs(1)).await;
    reply =
      antigravity::operation(transport, credentials, name).await.map_err(enrollment_failed)?;
  }
  Err(enrollment_timeout())
}

fn enrollment_timeout() -> ApplicationError {
  ApplicationError::invalid("Google account setup timed out; try signing in again")
    .with_code("login.enrollment_timeout")
}

fn ineligible() -> ApplicationError {
  ApplicationError::invalid(
    "This account is not eligible for Antigravity; check its access in Antigravity",
  )
  .with_code("login.account_ineligible")
}

fn enrollment_failed(error: Error) -> ApplicationError {
  // Reclassify at the local enrollment boundary, not by inspecting the vendor body.
  // Keep the original status and allowlisted transport metadata.
  ApplicationError::from(error)
    .with_code("login.enrollment_failed")
    .with_message("Google account setup could not be completed; try signing in again")
}
