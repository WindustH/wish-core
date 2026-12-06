//! Shared mechanisms without protocol, session or execution policy dependencies.
pub mod atomic_file;
pub mod bounded_file;
pub mod retry;
pub mod time;
pub mod token;

pub mod image_format;
pub mod media_format;

pub mod blocking;

pub mod control;

pub mod resource_id;

pub mod keyed_lock;
pub mod model_image;

pub mod memory;

/// Adapt a streaming SHA-256 digest to serializers and `io::copy` without buffering the input.
pub(crate) struct DigestWriter<'a>(pub(crate) &'a mut sha2::Sha256);
impl std::io::Write for DigestWriter<'_> {
  fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
    sha2::Digest::update(self.0, bytes);
    Ok(bytes.len())
  }
  fn flush(&mut self) -> std::io::Result<()> {
    Ok(())
  }
}
