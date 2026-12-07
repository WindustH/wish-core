//! Publish complete files without exposing partial writes or staging contents.
use std::{
  fs::{self, File, OpenOptions, Permissions},
  io::{self, Write},
  path::{Path, PathBuf},
};

#[cfg(windows)]
mod windows;

/// Create one directory exclusively, with no access for other local users from creation.
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    fs::DirBuilder::new().mode(0o700).create(path)?;
    if !fs::symlink_metadata(path)
      .is_ok_and(|metadata| metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0)
    {
      let _ = fs::remove_dir(path);
      return Err(io::Error::other("filesystem did not create a private directory"));
    }
    Ok(())
  }
  #[cfg(windows)]
  windows::create_private_dir(path)
}

pub(crate) fn create_private_file(path: &Path) -> io::Result<File> {
  let mut options = OpenOptions::new();
  options.create_new(true).write(true);
  #[cfg(unix)]
  std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
  // On Windows this is used only inside an exclusively created directory with a private DACL.
  options.open(path)
}

/// The private directory lets us apply the destination's existing permissions before publishing,
/// without giving those permissions to a temporary name in a public directory.
struct Staging {
  dir: PathBuf,
  file: PathBuf,
}
impl Staging {
  fn new(destination: &Path) -> io::Result<Self> {
    let dir = destination.with_file_name(format!(".{}.tmp", uuid::Uuid::new_v4()));
    create_private_dir(&dir)?;
    Ok(Self { file: dir.join("write"), dir })
  }
}
impl Drop for Staging {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.file);
    let _ = fs::remove_dir(&self.dir);
  }
}

/// Publish a complete private initial configuration without replacing a concurrently created one.
pub(crate) fn create_sync(path: &Path, bytes: &[u8]) -> io::Result<()> {
  let staging = Staging::new(path)?;
  let mut file = create_private_file(&staging.file)?;
  file.write_all(bytes)?;
  file.sync_all()?;
  drop(file);
  fs::hard_link(&staging.file, path)
}

/// Configuration rewrites must not inherit group/other access from older config files.
/// Preserve a more restrictive owner mode and the platform's existing permission semantics.
pub(crate) fn config_permissions(permissions: Permissions) -> Permissions {
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    Permissions::from_mode(permissions.mode() & 0o600)
  }
  #[cfg(not(unix))]
  {
    permissions
  }
}

pub fn write_sync(path: &Path, bytes: &[u8]) -> io::Result<()> {
  write_sync_with_permissions(path, bytes, None)
}
pub(crate) fn write_sync_with_permissions(
  path: &Path,
  bytes: &[u8],
  permissions: Option<Permissions>,
) -> io::Result<()> {
  let staging = Staging::new(path)?;
  let mut file = create_private_file(&staging.file)?;
  file.write_all(bytes)?;
  if let Some(permissions) = permissions {
    file.set_permissions(permissions)?;
  }
  file.sync_all()?;
  drop(file);
  fs::rename(&staging.file, path)
}
pub async fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
  write_with_permissions(path, bytes, None).await
}
pub async fn write_with_permissions(
  path: &Path,
  bytes: &[u8],
  permissions: Option<Permissions>,
) -> io::Result<()> {
  let path = path.to_owned();
  let bytes = bytes.to_owned();
  // Keep the cleanup guard on the writer even if its async caller goes away.
  super::blocking::io(move || write_sync_with_permissions(&path, &bytes, permissions))
    .await
    .map_err(io::Error::other)?
}
