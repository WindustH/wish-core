use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::fetch,
};

const NAME: &str = "zai_fetch";
const SUMMARY: &str = "zai webpage reader";

pub const REGISTRATION: Registration = Registration {
  extension: "zai",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "fetch", "reader"],
  service_presets: &["zai_reader"],
  model_override: false,
  permission: Permission::WebFetch,
  specification: || fetch::specification(NAME, SUMMARY),
  examples: fetch::examples,
  parse: fetch::parse,
};
