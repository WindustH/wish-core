//! Traversal never follows links below an explicitly selected root. A directory handle, not a
//! checked string path, is the authority for the next component.
#[cfg(unix)]
mod platform {
  use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
  use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
    path::Path,
  };

  pub(in crate::application::skills) type Identity = (u64, u64);
  pub(in crate::application::skills) struct Directory(OwnedFd);

  impl Directory {
    const FLAGS: OFlags =
      OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

    pub fn open(path: &Path) -> io::Result<Self> {
      // Resolve ancestors of the configured anchor, but not its final component.
      // A trailing slash would force symlink traversal before O_NOFOLLOW gets a say.
      let path: std::path::PathBuf = path.components().collect();
      Ok(Self(fs::open(&path, Self::FLAGS, Mode::empty())?))
    }
    pub fn child(&self, name: &OsStr) -> io::Result<Self> {
      Ok(Self(fs::openat(&self.0, name, Self::FLAGS, Mode::empty())?))
    }
    pub fn identity(&self) -> io::Result<Identity> {
      let stat = fs::fstat(&self.0)?;
      #[allow(clippy::unnecessary_cast)] // Stat field sizes vary by target.
      Ok((stat.st_dev as u64, stat.st_ino as u64))
    }
    pub fn file(&self, name: &OsStr) -> io::Result<File> {
      // Avoid opening known special files at all. NONBLOCK also covers a concurrent swap to a
      // FIFO between the initial stat and open; recheck the actual open handle before reading.
      let regular = |stat: fs::Stat| {
        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink == 1
      };
      if !regular(fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?) {
        return Err(super::not_regular());
      }
      let fd = fs::openat(
        &self.0,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
      )?;
      if !regular(fs::fstat(&fd)?) {
        return Err(super::not_regular());
      }
      Ok(File::from(fd))
    }
    pub fn entries(
      &self,
    ) -> io::Result<impl Iterator<Item = io::Result<(OsString, EntryKind)>> + use<>> {
      Ok(Dir::read_from(&self.0)?.map(|entry| {
        entry.map_err(io::Error::from).map(|entry| {
          let name = OsStr::from_bytes(entry.file_name().to_bytes()).to_owned();
          let kind = match entry.file_type() {
            FileType::Directory => EntryKind::Directory,
            FileType::RegularFile => EntryKind::File,
            FileType::Unknown => EntryKind::Unknown,
            _ => EntryKind::Other,
          };
          (name, kind)
        })
      }))
    }
    pub fn kind(&self, name: &OsStr) -> io::Result<EntryKind> {
      let stat = fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
      Ok(match FileType::from_raw_mode(stat.st_mode) {
        FileType::Directory => EntryKind::Directory,
        FileType::RegularFile => EntryKind::File,
        _ => EntryKind::Other,
      })
    }
  }
  use super::EntryKind;
}

#[cfg(windows)]
mod platform {
  use super::EntryKind;
  use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
      fs::{MetadataExt, OpenOptionsExt},
      io::AsRawHandle,
    },
    path::{Path, PathBuf},
    sync::Arc,
  };
  use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, GetFileInformationByHandle,
  };

  pub(in crate::application::skills) type Identity = (u32, u64);
  pub(in crate::application::skills) struct Directory {
    path: PathBuf,
    handle: Arc<File>,
    // Every traversed ancestor remains pinned: neither rename/delete nor opening it for writes
    // (including changing its reparse data) is shared while a descendant uses a native path.
    ancestors: Vec<Arc<File>>,
  }

  fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
      .read(true)
      .share_mode(FILE_SHARE_READ)
      .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
      .open(path)
  }
  fn info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    // The output is initialized on success; the owned file keeps its handle alive.
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
      return Err(io::Error::last_os_error());
    }
    Ok(info)
  }
  fn kind(metadata: &fs::Metadata) -> EntryKind {
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
      EntryKind::Other
    } else if metadata.is_dir() {
      EntryKind::Directory
    } else if metadata.is_file() {
      EntryKind::File
    } else {
      EntryKind::Other
    }
  }

  impl Directory {
    pub fn open(path: &Path) -> io::Result<Self> {
      Self::open_path(path.to_owned(), Vec::new())
    }
    fn open_path(path: PathBuf, ancestors: Vec<Arc<File>>) -> io::Result<Self> {
      let handle = open(&path)?;
      if kind(&handle.metadata()?) != EntryKind::Directory {
        return Err(io::Error::other("skill directory is not a plain directory"));
      }
      Ok(Self { path, handle: Arc::new(handle), ancestors })
    }
    pub fn child(&self, name: &OsStr) -> io::Result<Self> {
      let mut ancestors = self.ancestors.clone();
      ancestors.push(self.handle.clone());
      Self::open_path(self.path.join(name), ancestors)
    }
    pub fn identity(&self) -> io::Result<Identity> {
      let info = info(&self.handle)?;
      Ok((
        info.dwVolumeSerialNumber,
        u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
      ))
    }
    pub fn file(&self, name: &OsStr) -> io::Result<File> {
      let file = open(&self.path.join(name))?;
      if kind(&file.metadata()?) != EntryKind::File || info(&file)?.nNumberOfLinks != 1 {
        return Err(super::not_regular());
      }
      Ok(file)
    }
    pub fn entries(
      &self,
    ) -> io::Result<impl Iterator<Item = io::Result<(OsString, EntryKind)>> + use<>> {
      Ok(fs::read_dir(&self.path)?.map(|entry| {
        let entry = entry?;
        Ok((entry.file_name(), EntryKind::Unknown))
      }))
    }
    pub fn kind(&self, name: &OsStr) -> io::Result<EntryKind> {
      Ok(kind(&fs::symlink_metadata(self.path.join(name))?))
    }
  }
}

pub(super) use platform::{Directory, Identity};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EntryKind {
  Directory,
  File,
  Unknown,
  Other,
}

fn not_regular() -> std::io::Error {
  std::io::Error::other("skill instructions must be a regular, unlinked file")
}
