//! Uploads and reads attachments owned by a session.
use super::{
  app::App,
  error::{ApplicationError, blocking},
};
use crate::storage::blobs;
pub use crate::storage::blobs::Blob;
use serde::Serialize;
use std::{path::Path, sync::Arc};
/// An existence probe must not initialize files. A cold SessionSlot initializes its Library
/// while holding the session opening lock, the same lock acquired by release preparation.
pub(super) async fn require_owner(app: &Arc<App>, id: &str) -> Result<(), ApplicationError> {
  let management = app.management.clone();
  let id = id.to_owned();
  super::error::blocking(move || {
    if !management.exists(&id)? {
      return Err(ApplicationError::not_found());
    }
    Ok(())
  })
  .await
}
/// Metadata changes (and catalog reads which register aliases) publish alongside uploads.
/// Move the lease into the blocking job: dropping an HTTP future cannot cancel a disk write.
async fn with_library<T: Send + 'static>(
  app: &Arc<App>,
  owner: &str,
  operation: impl FnOnce(&Path) -> Result<T, ApplicationError> + Send + 'static,
) -> Result<T, ApplicationError> {
  let slot = match app.cached_session(owner).await {
    Some(slot) => slot,
    None => {
      // Do not start a cold Session just to browse or organize files. Release takes this
      // same lock before it examines the slot; recheck after waiting for an opener.
      let opening = app.lock_session_open(owner).await;
      if let Some(slot) = app.cached_session(owner).await {
        slot
      } else {
        let app = app.clone();
        let id = owner.to_owned();
        return blocking(move || {
          let _opening = opening;
          if !app.management.exists(&id)? {
            return Err(ApplicationError::not_found());
          }
          super::library::ensure(&app.data_dir, &app.storage, &id)?;
          operation(&app.data_dir.blobs(&id))
        })
        .await;
      }
    }
  };
  let publication = slot.publication().await?;
  blocking(move || {
    let _publication = publication;
    slot.require_live()?;
    operation(&slot.blob_dir)
  })
  .await
}
#[derive(Serialize)]
pub struct BlobMetadata {
  id: String,
  mime_type: String,
  byte_count: usize,
  version: String,
  folder: Option<String>,
  #[serde(flatten)]
  library: blobs::library::Entry,
}

pub async fn upload_stream<S, B, E>(
  app: &Arc<App>,
  owner: &str,
  stream: S,
  temporary: bool,
  name: Option<String>,
) -> Result<Blob, ApplicationError>
where
  S: futures_util::Stream<Item = Result<B, E>>,
  B: AsRef<[u8]>,
  E: std::fmt::Display,
{
  upload_published(app, owner, stream, temporary, name, None).await
}

pub(super) async fn upload_published<S, B, E>(
  app: &Arc<App>,
  owner: &str,
  stream: S,
  temporary: bool,
  name: Option<String>,
  publication: Option<super::session::BlobPublication>,
) -> Result<Blob, ApplicationError>
where
  S: futures_util::Stream<Item = Result<B, E>>,
  B: AsRef<[u8]>,
  E: std::fmt::Display,
{
  app.lifecycle.require_open()?;
  if name.as_ref().is_some_and(|name| name.len() > 1024) {
    return Err(ApplicationError::invalid("file name exceeds 1024 bytes"));
  }
  let directory = app.data_dir.blobs(owner);
  let slot = app.get_session(owner).await?;
  let publication = match publication {
    Some(guard) => guard,
    None => Arc::new(slot.publication().await?),
  };
  slot.require_live()?;
  let blob = blobs::save_upload_stream(&directory, stream, blobs::MAX_UPLOAD_BYTES).await?;
  let id = blob.id.clone();
  super::error::blocking(move || {
    let _publication = publication;
    slot.require_live()?;
    slot.aliases.blob(&id)?;
    Ok(blobs::library::record_upload(&directory, &id, name, temporary)?)
  })
  .await?;
  Ok(blob)
}
pub async fn link(
  app: &Arc<App>,
  owner: &str,
  path: &str,
  temporary: bool,
) -> Result<Blob, ApplicationError> {
  app.lifecycle.require_open()?;
  let directory = app.data_dir.blobs(owner);
  let input = path.to_owned();
  let slot = app.get_session(owner).await?;
  let publication = slot.publication().await?;
  let aliases = slot.aliases.clone();
  let path = super::error::blocking(move || aliases.expand(&input)).await?;
  slot.require_live()?;
  let blob = blobs::linked::register(&directory, &path).await?;
  let id = blob.id.clone();
  let name = std::path::Path::new(&blob.path).file_name().map(|s| s.to_string_lossy().into_owned());
  super::error::blocking(move || {
    let _publication = publication;
    slot.require_live()?;
    slot.aliases.blob(&id)?;
    Ok(blobs::library::record_upload(&directory, &id, name, temporary)?)
  })
  .await?;
  Ok(blob)
}

pub async fn list(
  app: &Arc<App>,
  owner: &str,
  start: usize,
  limit: usize,
  include_hidden: bool,
) -> Result<blobs::catalog::Page, ApplicationError> {
  list_in(app, owner, start, limit, include_hidden, None).await
}
pub async fn list_in(
  app: &Arc<App>,
  owner: &str,
  start: usize,
  limit: usize,
  include_hidden: bool,
  folder: Option<String>,
) -> Result<blobs::catalog::Page, ApplicationError> {
  super::pagination::validate_limit(limit, 200)?;
  if start > i64::MAX as usize {
    return Err(ApplicationError::invalid("start is too large"));
  }
  with_library(app, owner, move |directory| {
    let page = if let Some(folder) = folder {
      blobs::catalog::list_in(directory, start, limit, include_hidden, Some(&folder))?
    } else {
      blobs::catalog::list(directory, start, limit, include_hidden)?
    };
    let aliases = super::env_aliases::Aliases::open(directory)?;
    aliases.register(&page.items.iter().map(|item| item.id.clone()).collect::<Vec<_>>(), &[])?;
    Ok(page)
  })
  .await
}
pub async fn create_folder(
  app: &Arc<App>,
  owner: &str,
  input: blobs::library::FolderInput,
) -> Result<blobs::library::Folder, ApplicationError> {
  app.lifecycle.require_open()?;
  with_library(app, owner, move |directory| Ok(blobs::library::create_folder(directory, input)?))
    .await
}
pub async fn rename_folder(
  app: &Arc<App>,
  owner: &str,
  id: String,
  name: String,
) -> Result<blobs::library::Folder, ApplicationError> {
  app.lifecycle.require_open()?;
  with_library(app, owner, move |directory| {
    Ok(blobs::library::rename_folder(directory, &id, &name)?)
  })
  .await
}
pub async fn delete_folder(
  app: &Arc<App>,
  owner: &str,
  id: String,
) -> Result<(), ApplicationError> {
  app.lifecycle.require_open()?;
  with_library(app, owner, move |directory| Ok(blobs::library::delete_folder(directory, &id)?))
    .await
}
pub async fn move_library_items(
  app: &Arc<App>,
  owner: &str,
  input: blobs::library::FolderMove,
) -> Result<(), ApplicationError> {
  app.lifecycle.require_open()?;
  with_library(app, owner, move |directory| Ok(blobs::library::move_items(directory, input)?)).await
}
pub async fn update_library(
  app: &Arc<App>,
  owner: &str,
  blob: &str,
  patch: blobs::library::Patch,
) -> Result<blobs::library::Entry, ApplicationError> {
  app.lifecycle.require_open()?;
  let blob = blob.to_owned();
  with_library(app, owner, move |directory| {
    if !blobs::catalog::contains(directory, &blob)? {
      return Err(ApplicationError::not_found());
    }
    Ok(blobs::library::update(directory, &blob, patch)?)
  })
  .await
}
pub async fn delete(app: &Arc<App>, owner: &str, blob: &str) -> Result<(), ApplicationError> {
  app.lifecycle.require_open()?;
  if !blobs::is_blob_id(blob) {
    return Err(ApplicationError::not_found());
  }
  let directory = app.data_dir.blobs(owner);
  let blob = blob.to_owned();
  let slot = app.get_session(owner).await?;
  let owner = owner.to_owned();
  slot.check_admission()?;
  let publication = slot.blob_publication.clone().try_write_owned().map_err(|_| {
    ApplicationError::conflict("files are being added to this session")
      .with_code("session.files_pending")
  })?;
  super::error::blocking(move || {
    let _publication = publication;
    slot.require_live()?;
    let slot_app = slot.app.clone();
    slot.sender.with_image_dependencies(move |images| {
      if images.contains(&blob) {
        return Err(ApplicationError::conflict("This image is required by the current or standby generation, or a pending message; hide it from the Library instead"));
      }
      blobs::library::delete(&directory, &blob)?;
      if let Some(app) = slot_app.upgrade() { app.previews.revoke(&owner, Some(&blob)); }
      Ok(())
    })?
  }).await
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LibraryBatchAction {
  Delete,
  Hide,
  Show,
  Pin,
  Unpin,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryBatchRequest {
  pub ids: Vec<String>,
  pub action: LibraryBatchAction,
}

pub async fn batch_library(
  app: &Arc<App>,
  owner: &str,
  input: LibraryBatchRequest,
) -> Result<serde_json::Value, ApplicationError> {
  app.lifecycle.require_open()?;
  if input.ids.is_empty() || input.ids.len() > 500 {
    return Err(ApplicationError::invalid("ids must contain between 1 and 500 items"));
  }
  let mut seen = std::collections::HashSet::with_capacity(input.ids.len());
  let ids: Vec<String> = input.ids.into_iter().filter(|id| seen.insert(id.clone())).collect();

  if input.action == LibraryBatchAction::Delete {
    let directory = app.data_dir.blobs(owner);
    let slot = app.get_session(owner).await?;
    let owner = owner.to_owned();
    slot.check_admission()?;
    let publication = slot.blob_publication.clone().try_write_owned().map_err(|_| {
      ApplicationError::conflict("files are being added to this session")
        .with_code("session.files_pending")
    })?;
    return super::error::blocking(move || {
      let _publication = publication;
      slot.require_live()?;
      let slot_app = slot.app.clone();
      slot.sender.with_image_dependencies(move |images| {
        let mut failed = Vec::new();
        let mut deletable = Vec::new();
        for id in ids {
          if !blobs::is_blob_id(&id) {
            let err = ApplicationError::not_found();
            failed.push(err.batch_failure(id));
          } else if images.contains(&id) {
            let err = ApplicationError::conflict("This image is required by the current or standby generation, or a pending message; hide it from the Library instead").with_code("library.image_in_use");
            failed.push(err.batch_failure(id));
          } else {
            deletable.push(id);
          }
        }
        let mut succeeded = Vec::new();
        if !deletable.is_empty() {
          let (deleted, delete_failed) = blobs::library::delete_batch(&directory, &deletable)?;
          let upgraded = slot_app.upgrade();
          for id in deleted {
            if let Some(app) = &upgraded {
              app.previews.revoke(&owner, Some(&id));
            }
            succeeded.push(serde_json::json!({ "id": id }));
          }
          for (id, error) in delete_failed {
            let err: ApplicationError = error.into();
            failed.push(err.batch_failure(id));
          }
        }
        Ok(serde_json::json!({ "succeeded": succeeded, "failed": failed }))
      })?
    })
    .await;
  }

  let patch = match input.action {
    LibraryBatchAction::Hide => {
      blobs::library::Patch { visible: Some(false), pinned: None, display_name: None }
    }
    LibraryBatchAction::Show => {
      blobs::library::Patch { visible: Some(true), pinned: None, display_name: None }
    }
    LibraryBatchAction::Pin => {
      blobs::library::Patch { visible: None, pinned: Some(true), display_name: None }
    }
    LibraryBatchAction::Unpin => {
      blobs::library::Patch { visible: None, pinned: Some(false), display_name: None }
    }
    LibraryBatchAction::Delete => unreachable!(),
  };
  with_library(app, owner, move |directory| {
    let (updated, update_failed) = blobs::library::update_batch(directory, &ids, patch)?;
    let succeeded: Vec<serde_json::Value> = updated
      .into_iter()
      .map(|(id, entry)| serde_json::json!({ "id": id, "entry": entry }))
      .collect();
    let failed: Vec<serde_json::Value> = update_failed
      .into_iter()
      .map(|(id, error)| {
        let err: ApplicationError = error.into();
        err.batch_failure(id)
      })
      .collect();
    Ok(serde_json::json!({ "succeeded": succeeded, "failed": failed }))
  })
  .await
}

pub struct BlobReader {
  pub(super) path: std::path::PathBuf,
  pub file: tokio::fs::File,
  pub length: u64,
  pub mime_type: String,
  pub version: String,
}
pub async fn open(app: &Arc<App>, owner: &str, blob: &str) -> Result<BlobReader, ApplicationError> {
  use tokio::io::{AsyncReadExt, AsyncSeekExt};
  require_owner(app, owner).await?;
  if !blobs::is_blob_id(blob) {
    return Err(ApplicationError::not_found());
  }
  let path = blobs::linked::resolve(&app.data_dir.blobs(owner), blob).await?;
  let mut file = tokio::fs::File::open(&path).await.map_err(|error| {
    if error.kind() == std::io::ErrorKind::NotFound {
      ApplicationError::not_found()
    } else {
      ApplicationError::internal(error)
    }
  })?;
  let metadata = file.metadata().await.map_err(ApplicationError::internal)?;
  let length = metadata.len();
  let modified = metadata
    .modified()
    .ok()
    .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
    .map(|at| at.as_nanos())
    .unwrap_or(0);
  let version = format!("\"{blob}-{length}-{modified}\"");
  let mut prefix = [0; 512];
  let count = file.read(&mut prefix).await.map_err(ApplicationError::internal)?;
  file.rewind().await.map_err(ApplicationError::internal)?;
  let mime_type =
    blobs::stored_mime(&app.data_dir.blobs(owner), blob, &prefix[..count]).await.into();
  Ok(BlobReader { file, length, mime_type, version, path })
}
pub async fn metadata(
  app: &Arc<App>,
  owner: &str,
  blob: &str,
) -> Result<BlobMetadata, ApplicationError> {
  let item = open(app, owner, blob).await?;
  let id = blob.to_owned();
  let (library, folder) =
    with_library(app, owner, move |directory| Ok(blobs::library::item(directory, &id)?)).await?;
  Ok(BlobMetadata {
    id: blob.into(),
    mime_type: item.mime_type,
    byte_count: usize::try_from(item.length).map_err(ApplicationError::internal)?,
    version: item.version,
    folder,
    library,
  })
}

/// Stage bytes under a submission UUID without creating or publishing an empty session.
/// Content-addressed names make retries reuse the same file; acceptance adopts this directory.
pub async fn upload_draft_stream<S, B, E>(
  app: &Arc<App>,
  request_id: &str,
  stream: S,
) -> Result<Blob, ApplicationError>
where
  S: futures_util::Stream<Item = Result<B, E>>,
  B: AsRef<[u8]>,
  E: std::fmt::Display,
{
  app.lifecycle.require_open()?;
  let id = uuid::Uuid::parse_str(request_id)
    .map_err(|_| ApplicationError::invalid("draft request_id must be a UUID"))?
    .to_string();
  super::draft_uploads::upload_stream(app, id, stream).await
}
