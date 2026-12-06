//! The Windows counterpart of mkdir(0700): install an inheritable protected DACL at creation.
use std::{
  fs::OpenOptions,
  io,
  os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
  path::Path,
  ptr,
};
use windows_sys::Win32::{
  Foundation::LocalFree,
  Security::{
    Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
    PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
  },
  Storage::FileSystem::{
    CreateDirectoryW, FILE_FLAG_BACKUP_SEMANTICS, GetVolumeInformationByHandleW,
  },
  System::SystemServices::FILE_PERSISTENT_ACLS,
};

pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
  let name = path.file_name().ok_or_else(|| io::Error::other("missing directory name"))?;
  let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
  let parent = parent.canonicalize()?;
  let directory =
    OpenOptions::new().read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(&parent)?;
  let mut flags = 0;
  // Only ask for the flags; the directory provides a live handle to the target volume.
  if unsafe {
    GetVolumeInformationByHandleW(
      directory.as_raw_handle(),
      ptr::null_mut(),
      0,
      ptr::null_mut(),
      ptr::null_mut(),
      &mut flags,
      ptr::null_mut(),
      0,
    )
  } == 0
  {
    return Err(io::Error::last_os_error());
  }
  if flags & FILE_PERSISTENT_ACLS == 0 {
    return Err(io::Error::other("filesystem cannot enforce a private directory ACL"));
  }
  let path = parent.join(name);
  let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
  // Protected DACL: only the owner and LocalSystem, inherited by files and subdirectories.
  let sddl: Vec<u16> = "D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)".encode_utf16().chain([0]).collect();
  let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
  // Both strings are NUL terminated; the descriptor is owned by LocalAlloc on success.
  if unsafe {
    ConvertStringSecurityDescriptorToSecurityDescriptorW(
      sddl.as_ptr(),
      SDDL_REVISION_1,
      &mut descriptor,
      ptr::null_mut(),
    )
  } == 0
  {
    return Err(io::Error::last_os_error());
  }
  let attributes = SECURITY_ATTRIBUTES {
    nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
    lpSecurityDescriptor: descriptor,
    bInheritHandle: 0,
  };
  let result = if unsafe { CreateDirectoryW(path.as_ptr(), &attributes) } == 0 {
    Err(io::Error::last_os_error())
  } else {
    Ok(())
  };
  unsafe { LocalFree(descriptor) };
  result
}
