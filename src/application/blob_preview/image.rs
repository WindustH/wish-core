use super::{CachedPreview, Source, WORKERS, cached_preview, remember_preview};
use crate::application::{
  app::App,
  attachments,
  error::{ApplicationError, ErrorKind},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(super) struct Dimensions {
  pub width: u32,
  pub height: u32,
}
impl Dimensions {
  // The worker writes two big-endian u32 values immediately before the WebP payload.
  pub(super) const PREFIX_LEN: usize = 8;

  pub(super) fn write(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
    out.write_all(&self.width.to_be_bytes())?;
    out.write_all(&self.height.to_be_bytes())
  }

  fn read(prefix: &[u8]) -> Option<Self> {
    let (width, height) = prefix.split_at_checked(4)?;
    let width = u32::from_be_bytes(width.try_into().ok()?);
    let height = u32::from_be_bytes(height.try_into().ok()?);
    (width != 0 && height != 0).then_some(Self { width, height })
  }
}

#[derive(Clone)]
pub struct Preview {
  pub bytes: bytes::Bytes,
  pub width: u32,
  pub height: u32,
}

pub async fn prepare(
  app: &Arc<App>,
  owner: &str,
  blob: &str,
  width: u32,
) -> Result<Source, ApplicationError> {
  if ![384, 768, 1536].contains(&width) {
    return Err(ApplicationError::invalid("Image preview width must be 384, 768 or 1536"));
  }
  let opened = attachments::open(app, owner, blob).await?;
  if !matches!(
    opened.mime_type.as_str(),
    "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "image/bmp" | "image/tiff"
  ) {
    return Err(ApplicationError::invalid(
      "Image preview requires PNG, JPEG, WebP, GIF, BMP or TIFF",
    ));
  }

  // Older representations did not carry original dimensions; revalidate those with a 200.
  let key = format!("image-rust-v3:{:?}:{owner}:{}:{width}", app.data_dir.root(), opened.version);
  let etag = format!("\"image-{}\"", hex::encode(Sha256::digest(key.as_bytes())));
  Ok(Source { etag, key, file: opened.path })
}
pub async fn render(
  _app: &Arc<App>,
  source: Source,
  width: u32,
) -> Result<Preview, ApplicationError> {
  let Source { key, file, .. } = source;
  if let Some(CachedPreview::Image(preview)) = cached_preview(&key).await {
    return Ok(preview);
  }
  let _permit = tokio::time::timeout(std::time::Duration::from_secs(45), WORKERS.acquire())
    .await
    .map_err(|_| ApplicationError {
      code: None,
      kind: ErrorKind::Timeout,
      message: "Image preview queue timed out".into(),
      details: None,
    })?
    .map_err(ApplicationError::internal)?;
  if let Some(CachedPreview::Image(preview)) = cached_preview(&key).await {
    return Ok(preview);
  }
  let mut command = super::command("image", &file)?;
  command.arg(width.to_string());
  let result = super::execute(command, (16 * 1024 * 1024 + Dimensions::PREFIX_LEN) as u64).await?;
  let mut bytes = bytes::Bytes::from(result);
  let dimensions = bytes
    .get(..Dimensions::PREFIX_LEN)
    .and_then(Dimensions::read)
    .ok_or_else(|| ApplicationError::invalid("Unable to decode this file for preview"))?;
  let _prefix = bytes.split_to(Dimensions::PREFIX_LEN);
  if !bytes.starts_with(b"RIFF") || bytes.get(8..12) != Some(b"WEBP") {
    return Err(ApplicationError::invalid("Unable to decode this file for preview"));
  }
  let preview = Preview { bytes, width: dimensions.width, height: dimensions.height };
  remember_preview(key, CachedPreview::Image(preview.clone())).await;
  Ok(preview)
}
