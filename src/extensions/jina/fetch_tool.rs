use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::fetch,
};

const NAME: &str = "jina_fetch";
const SUMMARY: &str = "jina webpage reader";

pub const REGISTRATION: Registration = Registration {
  extension: "jina",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "fetch", "reader"],
  service_presets: &["jina_reader"],
  model_override: false,
  permission: Permission::WebFetch,
  specification: || fetch::specification(NAME, SUMMARY),
  examples: fetch::examples,
  parse: fetch::parse,
};
