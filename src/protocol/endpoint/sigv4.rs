//! AWS Signature Version 4: credentials proven by a signature rather than placed in a header.
//!
//! Bedrock does not take a key in a header - it takes a signature computed over the request as it
//! stands on the wire, which is why the signing happens at the moment a call is built: the path is
//! resolved, the body is rendered and the headers are merged, and only then is there something
//! complete enough to sign. What the account's credentials produce here is three headers -
//! `x-amz-date`, `authorization` and, for temporary credentials, `x-amz-security-token` - and the
//! secret itself never travels: it only derives the HMAC chain the signature is made with.
//!
//! Bedrock uses the standard SigV4 path normalization and double encoding, not the S3 rules.
//! Canonicalization affects only the signature, never the URL sent to the service.

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use url::Position;

use crate::utils::time::civil_date;

/// The credentials one AWS account signs with.
pub(crate) struct SigV4Credentials<'a> {
  /// The region the request is served from, which a signature's scope names.
  pub(crate) region: &'a str,
  /// The key id, which travels inside the `Authorization` header the signature builds.
  pub(crate) access_key_id: &'a str,
  /// The secret that derives the HMAC chain. It signs; it never travels.
  pub(crate) secret_access_key: &'a str,
  /// The token temporary credentials carry, which a signature names when there is one.
  pub(crate) session_token: Option<&'a str>,
}

/// The headers one signing produces, ready to be sent with the request that was signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SigV4Headers {
  /// `x-amz-date`: when the signature was made, `YYYYMMDDTHHMMSSZ`.
  pub(crate) x_amz_date: String,
  /// `authorization`: the `AWS4-HMAC-SHA256` header the service verifies.
  pub(crate) authorization: String,
  /// `x-amz-security-token`, for credentials that carry one.
  pub(crate) x_amz_security_token: Option<String>,
}

/// Signs one request as it stands on the wire.
///
/// The URL is split into the host, path and query AWS signs over, and `method`, `service` and
/// `body` complete what the signature covers. The steps in between are AWS's own: the canonical
/// request (method, path, query, the headers that are signed, the body's SHA-256), the string to
/// sign (algorithm, date, credential scope, the canonical request's SHA-256), the HMAC key chain
/// (secret, date, region, service), and the signature that chain makes of the string to sign. The
/// date comes from `now`, the same timestamp the endpoint uses to check credential expiry.
///
/// # Errors
///
/// [`Err`] for an invalid signing URL or malformed percent escape in its query.
pub(crate) fn sign(
  url: &str,
  method: &str,
  service: &str,
  body: &[u8],
  credentials: &SigV4Credentials<'_>,
  now: u64,
) -> Result<SigV4Headers, String> {
  // Use the same URL parser as the HTTP transport. It resolves dot segments, lowercases DNS
  // names and strips default ports; the authority slice retains any non-default port.
  let url = reqwest::Url::parse(url).map_err(|error| format!("invalid signing URL: {error}"))?;
  if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
    return Err("signing URL must have an HTTP(S) host".into());
  }
  let host = &url[Position::BeforeHost..Position::AfterPort];
  let path = canonical_path(url.path());
  let query = canonical_query(url.query().unwrap_or_default())?;
  let amz_date = format_amz_date(now);
  let date_stamp = &amz_date[..8];
  let payload_hash = hex::encode(Sha256::digest(body));

  // Canonical headers: host, x-amz-date, and the session token's header when the credentials carry
  // one. Other headers may travel unsigned - AWS requires only that the signed list names what the
  // signature actually covered.
  let session_token = credentials.session_token.map(str::trim).filter(|token| !token.is_empty());
  let mut signed_names = vec![String::from("host"), String::from("x-amz-date")];
  let mut canonical_headers = format!("host:{host}\nx-amz-date:{amz_date}\n");
  if let Some(token) = session_token {
    signed_names.push(String::from("x-amz-security-token"));
    canonical_headers.push_str("x-amz-security-token:");
    canonical_headers.push_str(token);
    canonical_headers.push('\n');
  }
  let signed_headers = signed_names.join(";");

  let canonical_request =
    format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}");
  let scope = format!("{date_stamp}/{}/{service}/aws4_request", credentials.region);
  let string_to_sign = format!(
    "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
    hex::encode(Sha256::digest(canonical_request.as_bytes()))
  );
  let signing_key = derive_signing_key(credentials, date_stamp, service)?;
  let signature = hex::encode(compute_hmac(&signing_key, string_to_sign.as_bytes())?);

  Ok(SigV4Headers {
    x_amz_date: amz_date,
    authorization: format!(
      "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
      credentials.access_key_id
    ),
    x_amz_security_token: session_token.map(str::to_owned),
  })
}

/// Normalize duplicate slashes, then escape the wire path again without escaping separators.
/// A model ID's `%3A` or `%2F` becomes `%253A` or `%252F` only in the signature.
fn canonical_path(path: &str) -> String {
  let mut canonical = String::new();
  for segment in path.split('/').filter(|segment| !segment.is_empty()) {
    canonical.push('/');
    canonical.push_str(&uri_encode(segment.as_bytes()));
  }
  if canonical.is_empty() || path.ends_with('/') {
    canonical.push('/');
  }
  canonical
}

/// Encode each query key and value separately, then sort by encoded key and value.
fn canonical_query(query: &str) -> Result<String, String> {
  let mut pairs = Vec::new();
  for pair in query.split('&').filter(|pair| !pair.is_empty()) {
    let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
    pairs.push((encode_query_component(key)?, encode_query_component(value)?));
  }
  pairs.sort_unstable();
  Ok(pairs.into_iter().map(|(key, value)| format!("{key}={value}")).collect::<Vec<_>>().join("&"))
}

/// SigV4 query components are byte strings, not form data: `+` is literal, and a percent
/// escape need not represent UTF-8. Decode only `%HH` before re-encoding for sorting.
fn encode_query_component(value: &str) -> Result<String, String> {
  let mut bytes = Vec::with_capacity(value.len());
  let mut rest = value.as_bytes();
  while let Some((&byte, tail)) = rest.split_first() {
    if byte == b'%' {
      let mut decoded = [0];
      let invalid = || "malformed percent escape in signing query".to_owned();
      hex::decode_to_slice(tail.get(..2).ok_or_else(invalid)?, &mut decoded)
        .map_err(|_| invalid())?;
      bytes.push(decoded[0]);
      rest = &tail[2..];
    } else {
      bytes.push(byte);
      rest = tail;
    }
  }
  Ok(uri_encode(&bytes))
}

fn uri_encode(bytes: &[u8]) -> String {
  use std::fmt::Write;
  let mut encoded = String::with_capacity(bytes.len());
  for &byte in bytes {
    if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
      encoded.push(char::from(byte));
    } else {
      let _ = write!(encoded, "%{byte:02X}");
    }
  }
  encoded
}

/// A moment in UTC seconds, spelled the SigV4 way: `YYYYMMDDTHHMMSSZ`, whose first eight
/// characters are the day a credential scope names.
pub(super) fn format_amz_date(seconds: u64) -> String {
  let (year, month, day) = civil_date(seconds / 86_400);
  let second_of_day = seconds % 86_400;
  format!(
    "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
    second_of_day / 3600,
    (second_of_day % 3600) / 60,
    second_of_day % 60
  )
}

/// The key a signature is made with: the secret, run through the HMAC chain of the day, the
/// region, the service and the fixed terminator, so the secret itself never signs anything.
fn derive_signing_key(
  credentials: &SigV4Credentials<'_>,
  date_stamp: &str,
  service: &str,
) -> Result<Vec<u8>, String> {
  let k_date = compute_hmac(
    format!("AWS4{}", credentials.secret_access_key).as_bytes(),
    date_stamp.as_bytes(),
  )?;
  let k_region = compute_hmac(&k_date, credentials.region.as_bytes())?;
  let k_service = compute_hmac(&k_region, service.as_bytes())?;
  compute_hmac(&k_service, b"aws4_request")
}

/// HMAC-SHA256 accepts keys of any length (RFC 2104), so the error is a formality kept for the
/// day a caller derives keys some other way.
fn compute_hmac(key: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
  let mut mac = Hmac::<Sha256>::new_from_slice(key)
    .map_err(|error| format!("an HMAC rejected its key: {error}"))?;
  mac.update(data);
  Ok(mac.finalize().into_bytes().to_vec())
}
