//! Bounded credential-free artifact redirects; storage remains with the caller.
use crate::{
  protocol::attempt::{Call, Method, Transport},
  transport::ReqwestTransport,
};
/// Select the transport at the same boundary that validates the URL. A DNS preflight on its
/// own would not constrain the DNS lookup actually used for the connection.
pub(crate) fn destination(
  transport: &ReqwestTransport,
  url: &str,
  trusted_base: &str,
) -> Result<(reqwest::Url, ReqwestTransport), String> {
  let target = super::artifact_destinations::validate(url, trusted_base)?;
  let selected = if super::artifact_destinations::trusted(&target, trusted_base) {
    transport.clone()
  } else {
    transport
      .with_default_resolver::<super::artifact_destinations::PublicDns>()
      .map_err(|e| e.to_string())?
  };
  Ok((target, selected))
}

pub(crate) async fn download(
  transport: &ReqwestTransport,
  url: &str,
  user_agent: &str,
  trusted_base: &str,
) -> Result<Vec<u8>, String> {
  let (mut url, mut selected) = destination(transport, url, trusted_base)?;
  // CDN requests and redirects never receive account credentials.
  for _ in 0..5 {
    let reply = selected
      .execute(&Call {
        method: Method::Get,
        url: url.to_string(),
        headers: vec![("user-agent".into(), user_agent.into())],
        body: bytes::Bytes::new(),
      })
      .await
      .map_err(|e| e.to_string())?;
    if reply.is_success() {
      return Ok(reply.body);
    }
    if matches!(reply.status, 301 | 302 | 303 | 307 | 308) {
      let next = url
        .join(reply.get_header("location").ok_or("image redirect has no location")?)
        .map_err(|_| "invalid image redirect")?;
      (url, selected) = destination(transport, next.as_str(), trusted_base)?;
    } else {
      return Err(format!("generated image download failed (HTTP {})", reply.status));
    }
  }
  Err("too many generated image redirects".into())
}
