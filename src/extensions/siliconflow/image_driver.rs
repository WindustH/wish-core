//! Supplier-owned image execution, preparation and capability policy.
use crate::extensions::image_runtime::*;
use crate::extensions::shared::auth;
use crate::protocol::{
  attempt::Call,
  endpoint::{Credentials, Draft},
  error::Error,
};
use serde_json::Value;
pub struct SiliconflowImages;
pub static DRIVER: SiliconflowImages = SiliconflowImages;
impl ImageDriver for SiliconflowImages {
  fn id(&self) -> &'static str {
    "siliconflow"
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
    super::image::generation(model, prompt, parameters)
  }
  fn decode(
    &self,
    body: &Value,
    _current_url: &str,
    _result_url: Option<&str>,
  ) -> Result<ImageReply, Error> {
    crate::extensions::siliconflow::image::decode(body)
  }
}
