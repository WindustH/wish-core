//! Archive a structural subtree as one durable release, independent of folder placement.
use super::{App, Error, Include, Writer, blocking};
use crate::application::{
  error::{ErrorKind, package_work},
  peer_commands::may_manage_id,
  session::{Descriptor, SessionSlot},
  session_edit::{ReleaseTarget, finish_target, prepare_release, seal_release},
};
use crate::storage::management::archives::{SessionMember, SessionTree};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};

pub(super) async fn archive(
  app: &Arc<App>,
  id: &str,
  options: Include,
  actor: Option<&Descriptor>,
) -> Result<Value, Error> {
  let db = app.management.clone();
  let root = id.to_owned();
  let tree = blocking(move || Ok(db.session_tree(&root)?)).await?;
  if let Some(actor) = actor {
    authorize(actor, &tree)?;
  }
  let solo = tree.members.len() == 1;
  let mut targets = Vec::with_capacity(tree.members.len());
  // Same ID order as folder releases. Hold the draft, opening, edit and publication
  // guards for every member until the catalog has committed and cleanup has finished.
  for member in &tree.members {
    let target =
      prepare_release(app, &member.id, true).await.map_err(|error| match error.kind {
        ErrorKind::NotFound => Error::tree_changed(),
        ErrorKind::Conflict if !solo => {
          let message = format!("session {}: {error}", member.id);
          error.with_message(message)
        }
        _ => error,
      })?;
    targets.push(target);
  }
  seal_release(&mut targets)?;
  let worker = app.clone();
  let (manifest, targets) = package_work(true, move || {
    let manifest = commit(&worker, &tree, &mut targets, options)?;
    Ok((manifest, targets))
  })
  .await?;
  let root = targets.iter().find(|target| target.id == id).ok_or_else(Error::not_found)?;
  let session_ids: Vec<_> = targets.iter().map(|target| &target.id).collect();
  let _ = app.events.send(json!({"type":"session_archived","id":id,"parent_id":root.parent_id,
    "archive":manifest,"session_ids":session_ids}));
  let archive_id = solo.then(|| super::package_id(&manifest)).transpose()?;
  // If any filesystem cleanup fails, continue the rest; restart can replay pending journals.
  let mut cleanup = Ok(());
  for target in targets {
    cleanup = cleanup.and(finish_target(app, target, archive_id).await);
  }
  cleanup?;
  Ok(manifest)
}

fn authorize(actor: &Descriptor, tree: &SessionTree) -> Result<(), Error> {
  let root =
    tree.members.iter().find(|member| member.id == tree.root).ok_or_else(Error::not_found)?;
  let refused = |ids: Vec<&str>| Error {
    code: None,
    kind: ErrorKind::Forbidden,
    message: "you cannot archive one or more sessions in the group".into(),
    details: Some(json!({"refused_ids":ids})),
  };
  let manages =
    |member: &SessionMember| may_manage_id(actor, &member.id, member.created_by.as_deref());
  if !manages(root) {
    return Err(refused(vec![&root.id]));
  }
  let mut children: HashMap<&str, Vec<&SessionMember>> = HashMap::new();
  for member in &tree.members {
    if member.id != tree.root
      && let Some(parent) = &member.parent_id
    {
      children.entry(parent).or_default().push(member);
    }
  }
  let mut denied = Vec::new();
  let mut parents = vec![(root, true)];
  while let Some((parent, allowed)) = parents.pop() {
    for child in children.remove(parent.id.as_str()).into_iter().flatten() {
      // Natural creator edges transitively confer access from an authorized parent;
      // merely mounting a session under that parent doesn't grant permission.
      let eligible = manages(child) || allowed && child.created_by.as_ref() == Some(&parent.id);
      if !eligible {
        denied.push(child.id.as_str());
      }
      parents.push((child, eligible));
    }
  }
  if denied.is_empty() {
    Ok(())
  } else {
    denied.sort_unstable();
    Err(refused(denied))
  }
}

fn commit(
  app: &App,
  tree: &SessionTree,
  targets: &mut [ReleaseTarget],
  options: Include,
) -> Result<Value, Error> {
  // Refuse stale membership before spending time or disk packaging. Check again in the
  // same SQLite transaction as catalog insertion/removal: a new child can still appear.
  app.management.check_session_tree(tree)?;
  let senders: Vec<_> =
    targets.iter().filter_map(|target| target.idle.as_ref().map(|s| s.create_sender())).collect();
  let _frozen: Vec<_> =
    senders.iter().map(|sender| sender.freeze_publication()).collect::<Result<_, _>>()?;
  let manifest = if let [target] = targets {
    super::session::pack(app, &target.id, target.record.take(), options, false)?
  } else {
    pack(app, tree, targets, options)?
  };
  let archive_id = super::package_id(&manifest)?;
  if targets.len() > 1 {
    for target in targets.iter_mut() {
      target.journal.archive_id = Some(archive_id.to_owned());
    }
  }
  let targets = &*targets;
  let slots: Vec<_> = targets.iter().filter_map(|target| target.slot.as_deref()).collect();
  let result = SessionSlot::commit_removals(&slots, || {
    if let [target] = targets {
      // Use the existing solo recovery format (one pending journal in the archive row).
      super::persist(app, &manifest, Some((&target.journal, tree)))?;
    } else {
      let releases: Vec<_> =
        targets.iter().map(|target| (target.id.as_str(), &target.journal)).collect();
      app.management.release_session_group(tree, &releases, Some(&manifest))?;
    }
    Ok(())
  });
  if let Err(error) = result {
    match std::fs::remove_file(app.data_dir.packages(false).join(format!("{archive_id}.zip"))) {
      Ok(()) => {}
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(error) => return Err(Error::internal(error)),
    }
    return Err(error);
  }
  Ok(manifest)
}

fn pack(
  app: &App,
  tree: &SessionTree,
  targets: &mut [ReleaseTarget],
  options: Include,
) -> Result<Value, Error> {
  let root = targets.iter().find(|target| target.id == tree.root).ok_or_else(Error::not_found)?;
  let name = root.record["session"]["name"].as_str().unwrap_or(&root.id);
  let mut writer = Writer::new(app, "session_group", Some(&root.id), name, None, false)?;
  writer.manifest["included_sessions"] = json!(targets.len());
  writer.manifest["counts"]["sessions"] = json!(targets.len());
  writer.json("sessions.json", &json!(tree))?;
  for target in targets {
    writer.session_directory(&target.id)?;
    super::session::write_session(app, &target.id, target.record.take(), options, &mut writer)?;
  }
  writer.finish()
}
