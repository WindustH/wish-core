//! Folder organization and list ordering, with change notifications.
use crate::application::app::App;
use crate::application::error::ApplicationError;
use crate::storage::management::FolderRecord;
use crate::utils::time::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

fn announce(app: &App) {
  let _ = app.events.send(json!({"type": "list_changed"}));
}
fn named(name: String) -> Result<String, ApplicationError> {
  let name = name.trim().to_owned();
  if name.is_empty() {
    return Err(ApplicationError::invalid("a folder needs a name"));
  }
  Ok(name)
}

/// Every folder, by name.
pub async fn list(app: Arc<App>) -> Result<Value, ApplicationError> {
  super::error::blocking(move || Ok(json!(app.management.folders()?))).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewFolder {
  name: String,
  /// The folder it goes in; none for the root.
  #[serde(default)]
  parent: Option<String>,
}
pub async fn create(app: Arc<App>, input: NewFolder) -> Result<Value, ApplicationError> {
  super::error::blocking(move || {
    let folder = FolderRecord {
      id: uuid::Uuid::new_v4().to_string(),
      name: named(input.name)?,
      parent: input.parent,
      pinned: false,
      created_at: Timestamp::now().0,
    };
    app.management.create_folder(&folder)?;
    announce(&app);
    Ok(json!(folder))
  })
  .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rename {
  name: String,
}
pub async fn rename(app: Arc<App>, id: String, input: Rename) -> Result<Value, ApplicationError> {
  super::error::blocking(move || {
    app.management.rename_folder(&id, &named(input.name)?)?;
    announce(&app);
    Ok(json!(app.management.folder(&id)?.ok_or_else(ApplicationError::not_found)?))
  })
  .await
}
/// Counts descendants from the index, independent of list pagination.
pub async fn preview(app: Arc<App>, id: String) -> Result<Value, ApplicationError> {
  super::error::blocking(move || {
    let tree = app.management.folder_tree(&id)?;
    Ok(json!({"revision":tree.revision()?,"subfolders":tree.folders.len()-1,"sessions":tree.sessions.len()}))
  }).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Move {
  /// Sessions and folders.
  ids: Vec<String>,
  /// Where they go; none for the root.
  folder: Option<String>,
}
pub async fn move_entries(app: Arc<App>, input: Move) -> Result<(), ApplicationError> {
  super::error::blocking(move || {
    app.management.place(&input.ids, input.folder.as_deref())?;
    announce(&app);
    Ok(())
  })
  .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
  /// Sessions and folders.
  ids: Vec<String>,
  pinned: bool,
}
pub async fn pin(app: Arc<App>, input: Pin) -> Result<(), ApplicationError> {
  super::error::blocking(move || {
    app.management.pin(&input.ids, input.pinned)?;
    announce(&app);
    Ok(())
  })
  .await
}
