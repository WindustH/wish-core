//! runninghub extension. Owns its service contracts.
pub mod endpoint;
pub(crate) mod image;
pub(crate) mod image_tool;
pub mod image_upload;
pub mod upload;
pub(crate) mod video;
pub mod video_contract;
pub mod video_options;
pub(crate) mod video_tool;

pub(crate) mod image_driver;

pub(crate) mod runninghub_video_driver;

pub(crate) mod execution;

pub(crate) mod package;

/// Model IDs occupy complete URL path components; namespaced supplier IDs are legitimate.
fn validate_model_path(model: &str) -> Result<(), crate::protocol::error::Error> {
  if model.len() <= 256
    && model.split('/').all(|part| {
      !part.is_empty()
        && part != "."
        && part != ".."
        && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    })
  {
    return Ok(());
  }
  Err(crate::protocol::error::Error::Build("invalid RunningHub model path".into()))
}
