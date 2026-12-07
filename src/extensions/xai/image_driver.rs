//! Supplier-owned image execution, preparation and capability policy.
use crate::extensions::image_runtime::*;
use crate::extensions::shared::auth;
use crate::protocol::{
  attempt::Call,
  endpoint::{Credentials, Draft},
  error::Error,
};
use serde_json::Value;
pub struct XaiImages;
pub static DRIVER: XaiImages = XaiImages;
impl ImageDriver for XaiImages {
  fn id(&self) -> &'static str {
    "xai"
  }
  fn credentials_ready(&self, c: &Credentials) -> bool {
    auth::bearer_ready(c)
  }
  fn call(
    &self,
    base: &str,
    path: &str,
    credentials: &Credentials,
    draft: Draft,
  ) -> Result<Call, Error> {
    auth::bearer_call(base, path, credentials, draft)
  }
  fn submission(&self, model: &str, prompt: &str, parameters: &Parameters) -> Result<Draft, Error> {
    super::image::submission(model, prompt, parameters, &[])
  }
  fn decode(
    &self,
    body: &Value,
    _current_url: &str,
    _result_url: Option<&str>,
  ) -> Result<ImageReply, Error> {
    crate::extensions::xai::image::decode(body)
  }
  fn max_output_images(&self) -> u64 {
    10
  }
  fn capabilities(&self, model: &str) -> ImageCapabilities {
    super::image::capabilities(model)
  }
  fn validate(&self, model: &str, parameters: &Parameters) -> Result<(), Error> {
    super::image::validate(model, parameters)
  }
  fn merge_options(
    &self,
    model: &str,
    defaults: Parameters,
    options: &Parameters,
  ) -> Result<Parameters, Error> {
    let values = super::image::merge_options(defaults, options)?;
    self.validate(model, &values)?;
    Ok(values)
  }
  fn with_images(
    &self,
    model: &str,
    prompt: &str,
    parameters: &Parameters,
    images: &[ReferenceInput],
    _references: &[PreciseReference],
    _overlay: Option<&EditOverlay>,
  ) -> Result<Draft, Error> {
    super::image::submission(model, prompt, parameters, images)
  }
}
