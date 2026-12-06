use std::io;

/// The group remains owned until the supervisor finishes or is dropped.
pub(in crate::task) struct ProcessTree {
  pid: u32,
  armed: bool,
}
impl ProcessTree {
  pub fn attach(child: &tokio::process::Child) -> io::Result<Self> {
    Ok(Self { pid: child.id().ok_or_else(super::missing_process)?, armed: true })
  }
  pub fn signal(&self, force: bool) -> io::Result<()> {
    // A group is addressed by a negated PID. PID 0 would signal the caller's own group and PID 1
    // every process the caller may signal; neither can be a child this tree owns. A PID outside
    // pid_t would wrap to an unrelated target.
    if !(2..=i32::MAX as u32).contains(&self.pid) {
      return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid child process id"));
    }
    // SAFETY: the child was launched with process_group(0); a negative PID addresses that group.
    let result =
      unsafe { libc::kill(-(self.pid as i32), if force { libc::SIGKILL } else { libc::SIGTERM }) };
    if result == 0 {
      return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(error) }
  }
  pub fn disarm(&mut self) {
    self.armed = false;
  }
}
impl Drop for ProcessTree {
  fn drop(&mut self) {
    if self.armed {
      let _ = self.signal(true);
    }
  }
}
