//! Release a folder tree as one catalog mutation. Each removed session uses the normal
//! durable cleanup journal, including after a crash between catalog commit and file removal.
use super::{App, Error, Include, Writer, blocking};
use crate::application::{
  error::package_work,
  session::SessionSlot,
  session_edit::{ReleaseTarget, finish_target, prepare_release, seal_release},
};
use crate::storage::management::FolderTree;
use serde_json::{Value, json};
use std::sync::Arc;

pub async fn release(
  app: Arc<App>,
  root: String,
  revision: Option<String>,
  archive: bool,
) -> Result<Value, Error> {
  let owner = app.clone();
  app
    .lifecycle
    .while_open(|| app.lifecycle.tasks.spawn(release_tree(owner, root, revision, archive)))
    .ok_or_else(Error::shutting_down)?
    .await
    .map_err(Error::internal)?
}

async fn release_tree(
  app: Arc<App>,
  root: String,
  revision: Option<String>,
  archive: bool,
) -> Result<Value, Error> {
  let _permit = archive.then(super::permit).transpose()?;
  let db = app.management.clone();
  let tree = blocking(move || {
    let tree = db.folder_tree(&root)?;
    if let Some(expected) = revision
      && expected != tree.revision()?
    {
      return Err(Error::folder_changed());
    }
    db.check_folder_release_sessions(&tree)?;
    Ok(tree)
  })
  .await?;
  let mut targets = Vec::with_capacity(tree.sessions.len());
  // Stable lock order for overlapping subtree requests.
  for member in &tree.sessions {
    let target = prepare_release(&app, &member.id, true).await.map_err(|error| {
      if error.kind == crate::application::error::ErrorKind::Conflict {
        Error::conflict(format!("folder contains a busy session: {}", member.id))
          .with_code("folder.busy_session")
          .with_details(json!({"session_id": member.id}))
      } else {
        error
      }
    })?;
    targets.push(target);
  }
  seal_release(&mut targets)?;
  let worker = app.clone();
  let (result, targets) = package_work(archive, move || {
    let result = commit_tree(&worker, &tree, &mut targets, archive)?;
    Ok((result, targets))
  })
  .await?;
  if archive {
    let session_ids: Vec<_> = targets.iter().map(|target| &target.id).collect();
    let _ = app.events.send(
      json!({"type":"folder_archived","archive":result["archive"],"session_ids":session_ids}),
    );
  }
  let _ = app.events.send(json!({"type":"list_changed"}));
  // Finish all committed journals even if one filesystem cleanup has to be retried on restart.
  let mut cleanup = Ok(());
  for target in targets {
    cleanup = cleanup.and(finish_target(&app, target, None).await);
  }
  cleanup?;
  Ok(result)
}

fn commit_tree(
  app: &App,
  tree: &FolderTree,
  targets: &mut [ReleaseTarget],
  archive: bool,
) -> Result<Value, Error> {
  let senders: Vec<_> =
    targets.iter().filter_map(|t| t.idle.as_ref().map(|s| s.create_sender())).collect();
  let _frozen: Vec<_> = senders.iter().map(|s| s.freeze_publication()).collect::<Result<_, _>>()?;
  let manifest = if archive { Some(pack(app, tree, targets)?) } else { None };
  if let Some(m) = &manifest {
    let archive_id = super::package_id(m)?;
    for target in &mut *targets {
      target.journal.archive_id = Some(archive_id.to_owned());
    }
  }
  let slots: Vec<_> = targets.iter().filter_map(|t| t.slot.as_deref()).collect();
  let journals: Vec<_> = targets.iter().map(|t| (t.id.as_str(), &t.journal)).collect();
  let result = SessionSlot::commit_removals(&slots, || {
    Ok(app.management.release_folder(tree, &journals, manifest.as_ref())?)
  });
  if let Err(error) = result {
    if let Some(m) = manifest {
      std::fs::remove_file(
        app.data_dir.packages(false).join(format!("{}.zip", super::package_id(&m)?)),
      )
      .map_err(Error::internal)?;
    }
    return Err(error);
  }
  let ids: Vec<_> = targets.iter().map(|t| &t.id).collect();
  Ok(json!({"subfolders":tree.folders.len()-1, "session_ids":ids, "archive":manifest}))
}

fn pack(app: &App, tree: &FolderTree, targets: &mut [ReleaseTarget]) -> Result<Value, Error> {
  let root = tree.folders.iter().find(|f| f.id == tree.root).ok_or_else(Error::not_found)?;
  let mut w = Writer::new(app, "folder", None, &root.name, None, false)?;
  w.manifest["folder_id"] = json!(root.id);
  w.manifest["counts"]["subfolders"] = json!(tree.folders.len() - 1);
  w.manifest["counts"]["sessions"] = json!(targets.len());
  w.json("folders.json", &json!(tree))?;
  for target in targets {
    w.session_directory(&target.id)?;
    super::session::write_session(
      app,
      &target.id,
      target.record.take(),
      Include::default(),
      &mut w,
    )?;
  }
  w.finish()
}
