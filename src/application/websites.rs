//! Live website resources store an address on the development host, never a copy of its pages.
//! HTML files can also be served on an isolated preview origin with static sibling assets.
use super::{
  app::App,
  attachments,
  error::{ApplicationError, blocking},
};
use crate::storage::blobs;
use reqwest::Url;
use serde::Deserialize;
use std::{
  collections::HashMap,
  path::{Component, Path, PathBuf},
  sync::{Arc, Mutex},
  time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::sync::CancellationToken;

use blobs::{WEBSITE_MIME, WEBSITE_PREFIX};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Website {
  pub url: String,
  pub name: Option<String>,
  pub parent: Option<String>,
}

fn address(raw: &str) -> Result<Url, ApplicationError> {
  let url = Url::parse(raw.trim()).map_err(|_| {
    ApplicationError::invalid("Enter a local HTTP or HTTPS URL").with_code("website.url_invalid")
  })?;
  let local = match url.host() {
    Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
    None => false,
  };
  if !local
    || !matches!(url.scheme(), "http" | "https")
    || !url.username().is_empty()
    || url.password().is_some()
    || raw.len() > 8192
  {
    return Err(
      ApplicationError::invalid("Use an HTTP(S) URL on localhost or a loopback address")
        .with_code("website.local_address_required"),
    );
  }
  Ok(url)
}

pub async fn create(
  app: &Arc<App>,
  owner: &str,
  input: Website,
) -> Result<blobs::Blob, ApplicationError> {
  let url = address(&input.url)?;
  let name = blobs::library::display_name(
    input
      .name
      .as_deref()
      .map(str::trim)
      .filter(|s| !s.is_empty())
      .unwrap_or(&url[url::Position::BeforeHost..url::Position::AfterPort]),
  )?;
  attachments::require_owner(app, owner).await?;
  let slot = app.get_session(owner).await?;
  let guard = slot.blob_publication.clone().read_owned().await;
  blocking(move || {
    let _guard = guard;
    slot.require_live()?;
    let bytes = format!("{WEBSITE_PREFIX}{}\n{}", uuid::Uuid::new_v4(), url);
    let blob = blobs::save_website(&slot.blob_dir, bytes.as_bytes())?;
    let publish = || -> Result<(), ApplicationError> {
      slot.aliases.blob(&blob.id)?;
      blobs::library::record_in_folder(&slot.blob_dir, &blob.id, Some(name), input.parent)?;
      Ok(())
    };
    if let Err(error) = publish() {
      blobs::library::delete(&slot.blob_dir, &blob.id)?;
      return Err(error);
    }
    Ok(blob)
  })
  .await
}

pub enum PreviewTarget {
  Upstream { url: Url, entry: PathBuf },
  StaticDir { root: PathBuf, entry: PathBuf, entry_path: String },
  StaticBlob { file: PathBuf },
}

pub(crate) struct StaticFile {
  pub file: tokio::fs::File,
  pub length: u64,
  pub version: String,
  pub mime_type: String,
}

pub(crate) enum StaticError {
  NotFound,
  Internal,
}

impl PreviewTarget {
  pub fn kind(&self) -> &'static str {
    match self {
      Self::Upstream { .. } => "upstream",
      Self::StaticDir { .. } => "static_dir",
      Self::StaticBlob { .. } => "static_blob",
    }
  }

  pub fn site_path(&self) -> &str {
    match self {
      Self::Upstream { url, .. } => &url[url::Position::BeforePath..],
      Self::StaticDir { entry_path, .. } => entry_path.as_str(),
      Self::StaticBlob { .. } => "/",
    }
  }

  pub async fn available(&self) -> bool {
    let path = match self {
      Self::Upstream { entry, .. } | Self::StaticDir { entry, .. } => entry,
      Self::StaticBlob { file } => file,
    };
    tokio::fs::try_exists(path).await.unwrap_or(false)
  }

  pub(crate) async fn open_static(&self, raw_path: &str) -> Result<StaticFile, StaticError> {
    match self {
      Self::Upstream { .. } => Err(StaticError::NotFound),
      Self::StaticBlob { file } => {
        if raw_path != "/" {
          return Err(StaticError::NotFound);
        }
        open_regular_file(file, Some("text/html;charset=utf-8")).await
      }
      Self::StaticDir { root, entry, .. } => {
        let trimmed = raw_path.strip_prefix('/').unwrap_or(raw_path);
        let candidate = if trimmed.is_empty() {
          let index = root.join("index.html");
          match resolve_under_root(root, &index).await {
            Ok(path) => path,
            Err(_) => resolve_under_root(root, entry).await?,
          }
        } else {
          let decoded = percent_decode_utf8(trimmed).ok_or(StaticError::NotFound)?;
          if decoded.contains('\0') || decoded.contains('\\') {
            return Err(StaticError::NotFound);
          }
          let trailing_slash = decoded.ends_with('/');
          let rel = decoded.strip_suffix('/').unwrap_or(&decoded);
          let mut path = root.clone();
          for segment in rel.split('/') {
            if segment.is_empty() || segment.starts_with('.') {
              return Err(StaticError::NotFound);
            }
            path.push(segment);
          }
          if trailing_slash {
            path.push("index.html");
          }
          resolve_under_root(root, &path).await?
        };
        open_regular_file(&candidate, None).await
      }
    }
  }
}

async fn resolve_under_root(root: &Path, candidate: &Path) -> Result<PathBuf, StaticError> {
  let canonical = tokio::fs::canonicalize(candidate).await.map_err(|_| StaticError::NotFound)?;
  let relative = canonical.strip_prefix(root).map_err(|_| StaticError::NotFound)?;
  if relative.as_os_str().is_empty() {
    return Err(StaticError::NotFound);
  }
  for component in relative.components() {
    match component {
      Component::Normal(part) => {
        if part.to_str().is_none_or(|s| s.is_empty() || s.starts_with('.')) {
          return Err(StaticError::NotFound);
        }
      }
      _ => return Err(StaticError::NotFound),
    }
  }
  Ok(canonical)
}

async fn open_regular_file(
  path: &Path,
  forced_mime: Option<&'static str>,
) -> Result<StaticFile, StaticError> {
  let mut file = tokio::fs::File::open(path).await.map_err(|error| {
    if error.kind() == std::io::ErrorKind::NotFound {
      StaticError::NotFound
    } else {
      StaticError::Internal
    }
  })?;
  let metadata = file.metadata().await.map_err(|_| StaticError::Internal)?;
  if !metadata.is_file() {
    return Err(StaticError::NotFound);
  }
  let length = metadata.len();
  let modified = metadata
    .modified()
    .ok()
    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
    .map(|at| at.as_nanos())
    .unwrap_or(0);
  let mime_type = if let Some(mime) = forced_mime {
    mime.to_owned()
  } else if let Some(mime) = static_mime_for_path(path) {
    mime.to_owned()
  } else {
    let mut prefix = [0u8; 512];
    let count = file.read(&mut prefix).await.map_err(|_| StaticError::Internal)?;
    file.rewind().await.map_err(|_| StaticError::Internal)?;
    blobs::sniff_mime_type(&prefix[..count]).to_owned()
  };
  let version = format!("\"st-{length}-{modified}\"");
  Ok(StaticFile { file, length, version, mime_type })
}

fn static_mime_for_path(path: &Path) -> Option<&'static str> {
  let ext = path.extension()?.to_str()?.to_ascii_lowercase();
  Some(match ext.as_str() {
    "html" | "htm" => "text/html;charset=utf-8",
    "js" | "mjs" | "cjs" => "text/javascript;charset=utf-8",
    "css" => "text/css;charset=utf-8",
    "json" | "map" => "application/json;charset=utf-8",
    "wasm" => "application/wasm",
    "svg" => "image/svg+xml",
    "png" => "image/png",
    "jpg" | "jpeg" => "image/jpeg",
    "webp" => "image/webp",
    "gif" => "image/gif",
    "avif" => "image/avif",
    "ico" => "image/x-icon",
    "bmp" => "image/bmp",
    "woff" => "font/woff",
    "woff2" => "font/woff2",
    "ttf" => "font/ttf",
    "otf" => "font/otf",
    "mp4" | "m4v" => "video/mp4",
    "webm" => "video/webm",
    "ogv" => "video/ogg",
    "mp3" => "audio/mpeg",
    "ogg" | "oga" => "audio/ogg",
    "wav" => "audio/wav",
    "m4a" => "audio/mp4",
    "flac" => "audio/flac",
    "glb" => "model/gltf-binary",
    "gltf" => "model/gltf+json",
    "xml" => "application/xml;charset=utf-8",
    "xhtml" => "application/xhtml+xml;charset=utf-8",
    "txt" | "md" | "glsl" | "vert" | "frag" | "wgsl" | "obj" | "mtl" => "text/plain;charset=utf-8",
    "csv" => "text/csv;charset=utf-8",
    "vtt" => "text/vtt;charset=utf-8",
    "pdf" => "application/pdf",
    "bin" => "application/octet-stream",
    _ => return None,
  })
}

fn is_html_extension(name: &str) -> bool {
  Path::new(name)
    .extension()
    .and_then(|ext| ext.to_str())
    .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

fn percent_encode_segment(segment: &str) -> String {
  let mut out = String::with_capacity(segment.len());
  for byte in segment.bytes() {
    if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
      out.push(byte as char);
    } else {
      out.push_str(&format!("%{byte:02X}"));
    }
  }
  out
}

fn percent_decode_utf8(input: &str) -> Option<String> {
  let bytes = input.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'%' {
      if i + 2 >= bytes.len() {
        return None;
      }
      let hi = (bytes[i + 1] as char).to_digit(16)?;
      let lo = (bytes[i + 2] as char).to_digit(16)?;
      out.push(((hi << 4) | lo) as u8);
      i += 3;
    } else {
      out.push(bytes[i]);
      i += 1;
    }
  }
  String::from_utf8(out).ok()
}

pub async fn read(
  app: &Arc<App>,
  owner: &str,
  id: &str,
) -> Result<PreviewTarget, ApplicationError> {
  let source = attachments::open(app, owner, id).await?;
  let dir = app.data_dir.blobs(owner);
  if source.mime_type == WEBSITE_MIME && source.length <= 8300 {
    let mut text = String::new();
    source.file.take(8301).read_to_string(&mut text).await.map_err(ApplicationError::internal)?;
    let (key, raw) = text
      .strip_prefix(WEBSITE_PREFIX)
      .and_then(|s| s.split_once('\n'))
      .ok_or_else(|| ApplicationError::invalid("Invalid website resource"))?;
    uuid::Uuid::parse_str(key)
      .map_err(|_| ApplicationError::invalid("Invalid website resource"))?;
    return Ok(PreviewTarget::Upstream {
      url: address(raw)?,
      entry: blobs::description_path(&dir, id),
    });
  }
  let linked = blobs::read_description(&dir, id).await.ok().is_some_and(|blob| blob.linked);
  let is_html = if source.mime_type == "text/html" {
    true
  } else if matches!(
    source.mime_type.as_str(),
    "text/plain" | "application/xml" | "application/xhtml+xml"
  ) {
    let linked_html = linked
      && source.path.file_name().and_then(|name| name.to_str()).is_some_and(is_html_extension);
    if linked_html {
      true
    } else {
      let dir_clone = dir.clone();
      let blob_id = id.to_owned();
      let (entry, _) = blocking(move || Ok(blobs::library::item(&dir_clone, &blob_id)?)).await?;
      entry.display_name.or(entry.name).as_deref().is_some_and(is_html_extension)
    }
  } else {
    false
  };
  if !is_html {
    return Err(ApplicationError::invalid("Not a website or HTML resource"));
  }
  if linked {
    let canonical =
      tokio::fs::canonicalize(&source.path).await.map_err(|_| ApplicationError::not_found())?;
    let root = canonical
      .parent()
      .ok_or_else(|| ApplicationError::invalid("Invalid HTML file path"))?
      .to_path_buf();
    let entry_path = format!(
      "/{}",
      percent_encode_segment(
        canonical
          .file_name()
          .and_then(|name| name.to_str())
          .filter(|name| !name.is_empty() && !name.starts_with('.'))
          .ok_or_else(|| ApplicationError::invalid("Invalid HTML file name"))?,
      )
    );
    return Ok(PreviewTarget::StaticDir { root, entry: canonical, entry_path });
  }
  Ok(PreviewTarget::StaticBlob { file: source.path })
}

pub(crate) struct Preview {
  pub source: PreviewTarget,
  pub secret: String,
  owner: String,
  blob: String,
  stop: CancellationToken,
  expires: Instant,
  pub secure_cookies: std::sync::atomic::AtomicBool,
}

impl Preview {
  pub async fn closed(&self) {
    tokio::select! {
      _ = self.stop.cancelled() => {},
      _ = tokio::time::sleep_until(self.expires.into()) => {},
    }
  }
}

#[derive(Default)]
pub(crate) struct Previews(Mutex<HashMap<String, Arc<Preview>>>);
impl Previews {
  fn grants(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Preview>>> {
    self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
  }
  pub async fn issue(
    app: &Arc<App>,
    owner: String,
    blob: String,
  ) -> Result<(String, String, &'static str), ApplicationError> {
    app.lifecycle.require_open()?;
    let slot = app.get_session(&owner).await?;
    let _publication = slot.blob_publication.read().await;
    slot.require_live()?;
    let source = read(app, &owner, &blob).await?;
    let kind = source.kind();
    let label = format!("ws-{}", uuid::Uuid::new_v4().simple());
    let secret = uuid::Uuid::new_v4().simple().to_string();
    app
      .lifecycle
      .while_open(|| {
        let mut grants = app.previews.grants();
        if grants.len() >= 512 {
          return Err(
            ApplicationError::conflict("Too many active website previews")
              .with_code("website.preview_limit"),
          );
        }
        grants.insert(
          label.clone(),
          Arc::new(Preview {
            source,
            secret: secret.clone(),
            owner,
            blob,
            stop: app.lifecycle.stop.child_token(),
            secure_cookies: false.into(),
            expires: Instant::now() + Duration::from_secs(3600),
          }),
        );
        Ok((label, secret, kind))
      })
      .ok_or_else(ApplicationError::shutting_down)?
  }
  pub(crate) fn get(&self, label: &str) -> Option<Arc<Preview>> {
    self
      .grants()
      .get(label)
      .filter(|g| g.expires > Instant::now() && !g.stop.is_cancelled())
      .cloned()
  }
  pub(crate) fn close(&self, owner: &str, blob: &str, label: &str) {
    let mut grants = self.grants();
    if grants.get(label).is_some_and(|g| g.owner == owner && g.blob == blob)
      && let Some(grant) = grants.remove(label)
    {
      grant.stop.cancel();
    }
  }
  pub(super) fn revoke(&self, owner: &str, blob: Option<&str>) {
    self.grants().retain(|_, grant| {
      if grant.owner == owner && blob.is_none_or(|id| id == grant.blob) {
        grant.stop.cancel();
        false
      } else {
        true
      }
    });
  }
  pub(crate) fn discard(&self, label: &str) {
    if let Some(grant) = self.grants().remove(label) {
      grant.stop.cancel();
    }
  }
  pub(super) async fn reap(&self) {
    let entries = self.grants().clone();
    for (label, grant) in entries {
      if grant.expires <= Instant::now() || !grant.source.available().await {
        self.discard(&label);
      }
    }
  }
}
