//! Files are installed from private same-filesystem staging with no-replace directory renames.
//! Owned archive cleanup has a distinct name and never undoes the consumption transaction.
use super::{App, Consumption, Error, RestoreIntent, canonical_uuid, conflict, fault, package};
use std::{
  fs,
  io::{self, Write},
  path::{Path, PathBuf},
};

const MARKER: &str = ".restore-owner";
pub(super) fn assert_intent(intent: &RestoreIntent) -> Result<(), Error> {
  if [&intent.nonce, &intent.archive_id, &intent.request_id]
    .into_iter()
    .chain(intent.targets.iter())
    .all(|value| canonical_uuid(value))
  {
    Ok(())
  } else {
    Err(Error::internal("invalid restore journal identity"))
  }
}
fn stage_root(app: &App) -> PathBuf {
  app.data_dir.root().join(".restore-staging")
}
fn stage(app: &App, intent: &RestoreIntent) -> PathBuf {
  stage_root(app).join(&intent.nonce)
}
pub(super) fn make_private(path: &Path) -> Result<(), Error> {
  let mut builder = fs::DirBuilder::new();
  builder.recursive(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
  }
  builder.create(path).map_err(package::file_error)
}
pub(super) fn new_file(path: &Path) -> Result<fs::File, Error> {
  let mut options = fs::OpenOptions::new();
  options.write(true).create_new(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(0o600);
  }
  options.open(path).map_err(package::file_error)
}
fn mkdir_private(path: &Path) -> Result<(), Error> {
  let mut builder = fs::DirBuilder::new();
  #[cfg(unix)]
  {
    use std::os::unix::fs::DirBuilderExt;
    builder.mode(0o700);
  }
  builder.create(path).map_err(package::file_error)
}
fn directory(path: &Path) -> Result<(), Error> {
  match fs::symlink_metadata(path) {
    Ok(meta) if meta.is_dir() => Ok(()),
    Ok(_) => Err(Error::internal("managed restore path is not a directory")),
    Err(error) if error.kind() == io::ErrorKind::NotFound => mkdir_private(path),
    Err(error) => Err(package::file_error(error)),
  }
}
fn sync_directory(path: &Path) -> Result<(), Error> {
  let mut options = fs::OpenOptions::new();
  options.read(true);
  #[cfg(unix)]
  {
    use std::os::unix::fs::OpenOptionsExt;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY);
  }
  options.open(path).and_then(|file| file.sync_all()).map_err(package::file_error)
}
fn sync_tree(path: &Path) -> Result<(), Error> {
  for child in fs::read_dir(path).map_err(package::file_error)? {
    let child = child.map_err(package::file_error)?;
    if child.file_type().map_err(package::file_error)?.is_dir() {
      sync_tree(&child.path())?;
    }
  }
  sync_directory(path)
}
fn mark(directory: &Path, nonce: &str) -> Result<(), Error> {
  let mut file = fs::OpenOptions::new()
    .write(true)
    .create_new(true)
    .open(directory.join(MARKER))
    .map_err(package::file_error)?;
  file.write_all(nonce.as_bytes()).and_then(|_| file.sync_all()).map_err(package::file_error)
}
pub(super) fn exists(path: &Path) -> Result<bool, Error> {
  match fs::symlink_metadata(path) {
    Ok(_) => Ok(true),
    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
    Err(e) => Err(package::file_error(e)),
  }
}
pub(super) fn create_stage(app: &App, intent: &RestoreIntent) -> Result<PathBuf, Error> {
  assert_intent(intent)?;
  directory(&stage_root(app))?;
  let path = stage(app, intent);
  mkdir_private(&path)?;
  mark(&path, &intent.nonce)?;
  sync_directory(&path)?;
  sync_directory(&stage_root(app))?;
  sync_directory(app.data_dir.root())?;
  Ok(path)
}
pub(super) fn prepare(app: &App, intent: &RestoreIntent, path: &Path) -> Result<(), Error> {
  for id in &intent.targets {
    mark(&path.join("blobs").join(id), &intent.nonce)?;
    mark(&path.join("shell").join(id), &intent.nonce)?;
  }
  sync_tree(path)?;
  sync_directory(&stage_root(app))?;
  Ok(())
}
pub(super) fn install(app: &App, intent: &RestoreIntent, path: &Path) -> Result<(), Error> {
  if intent.targets.is_empty() {
    return Ok(());
  }
  for (sub, root) in [("blobs", app.data_dir.blob_root()), ("shell", app.data_dir.shell_root())] {
    directory(&root)?;
    for id in &intent.targets {
      no_replace(&path.join(sub).join(id), &root.join(id)).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
          conflict()
        } else {
          package::file_error(error)
        }
      })?;
      fault("installed_one");
    }
    sync_directory(&root)?;
    sync_directory(&path.join(sub))?;
  }
  sync_directory(app.data_dir.root())
}
fn marker(path: &Path) -> Result<Option<String>, Error> {
  if !fs::symlink_metadata(path).map_err(package::file_error)?.is_dir() {
    return Ok(None);
  }
  let rel = Path::new(MARKER);
  match super::super::writer::open_owned(path, rel) {
    Ok(file) => {
      use std::io::Read;
      let mut bytes = Vec::new();
      file.take(37).read_to_end(&mut bytes).map_err(package::file_error)?;
      Ok(String::from_utf8(bytes).ok())
    }
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
    Err(error) => Err(package::file_error(error)),
  }
}
fn remove_owned(path: &Path, nonce: &str, private_name: bool) -> Result<(), Error> {
  if !exists(path)? {
    return Ok(());
  }
  let ours = marker(path)?.as_deref() == Some(nonce);
  if ours {
    fs::remove_dir_all(path).map_err(package::file_error)?;
  } else if private_name {
    // A crash between mkdir and the marker can leave an empty private stage. Do not recurse
    // when its ownership is not proven, even under a server-generated 122-bit nonce.
    fs::remove_dir(path).map_err(package::file_error)?;
  } else {
    return Ok(());
  }
  sync_directory(path.parent().ok_or_else(|| Error::internal("restore path has no parent"))?)
}
pub(super) fn remove_stage(app: &App, intent: &RestoreIntent) -> Result<(), Error> {
  remove_owned(&stage(app, intent), &intent.nonce, true)
}
pub(super) fn rollback(app: &App, intent: &RestoreIntent) -> Result<(), Error> {
  for id in &intent.targets {
    remove_owned(&app.data_dir.blobs(id), &intent.nonce, false)?;
    remove_owned(&app.data_dir.shell(id), &intent.nonce, false)?;
  }
  remove_stage(app, intent)
}

pub(super) fn consume(app: &App, item: &Consumption) -> Result<(), Error> {
  #[cfg(feature = "restore-test-faults")]
  if std::env::var("WISH_RESTORE_TEST_FAULT").as_deref() == Ok("cleanup_fail") {
    return Err(Error::internal("injected archive restore cleanup failure"));
  }
  if !canonical_uuid(&item.archive_id) || !canonical_uuid(&item.request_id) {
    return Err(Error::internal("invalid consumption identity"));
  }
  let dir = app.data_dir.packages(false);
  let private = dir.join(format!(".restored-{}.removing", item.archive_id));
  if exists(&private)? {
    unlink_private(&dir, &private, item)?;
  }
  for ext in ["zip", "removing"] {
    let name = format!("{}.{ext}", item.archive_id);
    let source = dir.join(&name);
    if exists(&source)? {
      // Never remove a differently occupied path even if a local administrator replaced it
      // after commit. A package that was already moved is identified by the committed digest.
      verify(&dir, &name, item)?;
      no_replace(&source, &private).map_err(package::file_error)?;
      sync_directory(&dir)?;
      fault("zip_renamed");
      unlink_private(&dir, &private, item)?;
    }
  }
  if exists(&private)? {
    unlink_private(&dir, &private, item)?;
  }
  if exists(&dir)? {
    sync_directory(&dir)?;
  }
  fault("zip_unlinked");
  app.management.finish_restore_cleanup(item)?;
  Ok(())
}
fn verify(dir: &Path, name: &str, item: &Consumption) -> Result<(), Error> {
  let mut file =
    super::super::writer::open_owned(dir, Path::new(name)).map_err(package::file_error)?;
  let (digest, size) = package::checksum(&mut file, item.bytes)?;
  if digest != item.sha256 || size != item.bytes {
    return Err(Error::internal("consumed archive file identity changed"));
  }
  Ok(())
}
fn unlink_private(dir: &Path, path: &Path, item: &Consumption) -> Result<(), Error> {
  verify(
    dir,
    path
      .file_name()
      .and_then(|n| n.to_str())
      .ok_or_else(|| Error::internal("invalid cleanup name"))?,
    item,
  )?;
  fs::remove_file(path).map_err(package::file_error)?;
  sync_directory(dir)
}

#[cfg(target_os = "linux")]
fn no_replace(source: &Path, target: &Path) -> io::Result<()> {
  use std::{ffi::CString, os::unix::ffi::OsStrExt};
  let source = CString::new(source.as_os_str().as_bytes())?;
  let target = CString::new(target.as_os_str().as_bytes())?;
  let result = unsafe {
    libc::renameat2(
      libc::AT_FDCWD,
      source.as_ptr(),
      libc::AT_FDCWD,
      target.as_ptr(),
      libc::RENAME_NOREPLACE,
    )
  };
  if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}
#[cfg(target_os = "macos")]
fn no_replace(source: &Path, target: &Path) -> io::Result<()> {
  use std::{ffi::CString, os::unix::ffi::OsStrExt};
  let source = CString::new(source.as_os_str().as_bytes())?;
  let target = CString::new(target.as_os_str().as_bytes())?;
  let result = unsafe { libc::renamex_np(source.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };
  if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn no_replace(_: &Path, _: &Path) -> io::Result<()> {
  Err(io::Error::new(io::ErrorKind::Unsupported, "atomic no-replace rename is unavailable"))
}
