//! Short-lived, single-blob read grants for native media elements (which cannot set auth headers).
use super::*;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
const TTL: u64 = 3600;
fn signature(key: &str, path: &str, expires: u64, version: Option<&str>) -> Hmac<Sha256> {
  let mut mac =
    Hmac::<Sha256>::new_from_slice(key.as_bytes()).expect("HMAC accepts arbitrary key length");
  mac.update(format!("{path}\n{expires}").as_bytes());
  if let Some(version) = version {
    mac.update(format!("\n{version}").as_bytes());
  }
  mac
}
pub async fn grant(
  State(app): State<Arc<App>>,
  axum::extract::Path((owner, blob)): axum::extract::Path<(String, String)>,
) -> Result<Json<Value>, crate::server::error::ApiError> {
  let source = crate::application::attachments::open(&app, &owner, &blob).await?;
  // Native media elements can reuse decoded data for an identical URL even after
  // remounting. A versioned grant gives changed local files a fresh resource URL.
  let version = hex::encode(&Sha256::digest(source.version.as_bytes())[..16]);
  let path = format!("/sessions/{owner}/blobs/{blob}");
  let expires = crate::utils::time::unix_seconds() + TTL;
  let path = format!(
    "{path}?expires={expires}&v={version}&signature={}",
    hex::encode(
      signature(app.download_grant_key(), &path, expires, Some(&version)).finalize().into_bytes()
    )
  );
  Ok(Json(json!({"path":path,"expires_at":expires})))
}
pub(super) fn package_url(app: &App, path: &str, expires: u64) -> String {
  format!(
    "/api/v1{path}?expires={expires}&signature={}",
    hex::encode(signature(app.download_grant_key(), path, expires, None).finalize().into_bytes())
  )
}
pub fn authorized(request: &Request, key: &str) -> bool {
  if !matches!(*request.method(), Method::GET | Method::HEAD) {
    return false;
  }
  let uri = request.uri().path();
  // Normally the route layer receives a nested URI. Keep the signed path relative
  // to the API so a gateway or existing signed download may retain its prefix.
  let path = uri
    .strip_prefix("/api/v1")
    .filter(|p| p.starts_with('/'))
    .or_else(|| uri.strip_prefix("/api").filter(|p| p.starts_with('/')))
    .unwrap_or(uri);
  let parts: Vec<_> = path.split('/').collect();
  let blob = matches!(parts.as_slice(),["","sessions",owner,"blobs",id] if uuid::Uuid::parse_str(owner).is_ok() && crate::storage::blobs::is_blob_id(id));
  let export = matches!(parts.as_slice(),["","exports",id] if uuid::Uuid::parse_str(id).is_ok());
  let archive =
    matches!(parts.as_slice(),["","archives",id,"download"] if uuid::Uuid::parse_str(id).is_ok());
  if !blob && !export && !archive {
    return false;
  }
  let Some(query) = request.uri().query().filter(|q| q.len() < 200) else {
    return false;
  };
  let mut expires = None;
  let mut signed = None;
  let mut version = None;
  for field in query.split('&') {
    match field.split_once('=') {
      Some(("expires", value)) if expires.is_none() => {
        let Ok(value) = value.parse::<u64>() else { return false };
        expires = Some(value);
      }
      Some(("signature", value)) if signed.is_none() => {
        let Ok(value) = hex::decode(value) else { return false };
        signed = Some(value);
      }
      Some(("v", value))
        if version.is_none()
          && value.len() == 32
          && value.bytes().all(|b| b.is_ascii_hexdigit()) =>
      {
        version = Some(value)
      }
      _ => return false,
    }
  }
  let (Some(expires), Some(signed)) = (expires, signed) else {
    return false;
  };
  let now = crate::utils::time::unix_seconds();
  expires >= now
    && expires <= now.saturating_add(TTL)
    && signature(key, path, expires, version).verify_slice(&signed).is_ok()
}
