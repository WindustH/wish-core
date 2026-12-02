use super::{Preview, Source, WORKERS, cached};
use crate::application::{
  app::App,
  attachments,
  error::{ApplicationError, ErrorKind},
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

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

  let key = format!("image-rust-v2:{:?}:{owner}:{}:{width}", app.data_dir.root(), opened.version);
  let etag = format!("\"image-{:x}\"", Sha256::digest(key.as_bytes()));
  Ok(Source { etag, key, file: opened.path })
}
pub async fn render(
  _app: &Arc<App>,
  source: Source,
  width: u32,
) -> Result<Preview, ApplicationError> {
  let Source { key, file, .. } = source;
  if let Some(bytes) = cached(&key).await {
    return Ok(Preview { bytes });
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
  if let Some(bytes) = cached(&key).await {
    return Ok(Preview { bytes });
  }
  let mut command = super::command("image", &file)?;
  command.arg(width.to_string());
  let result = super::execute(command, 16 * 1024 * 1024).await?;
  let bytes = super::remember(key, result).await;
  Ok(Preview { bytes })
}
