use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::fetch,
};

const NAME: &str = "openai_fetch";
const SUMMARY: &str = "openai webpage reader";

pub const REGISTRATION: Registration = Registration {
  extension: "openai",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "fetch", "reader"],
  service_presets: &["codex_fetch"],
  model_override: false,
  permission: Permission::WebFetch,
  specification: || fetch::specification(NAME, SUMMARY),
  examples: fetch::examples,
  parse: fetch::parse,
};
