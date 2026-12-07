use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::fetch,
};

const NAME: &str = "deepseek_fetch";
const SUMMARY: &str = "deepseek webpage reader";

pub const REGISTRATION: Registration = Registration {
  extension: "deepseek",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "fetch", "reader"],
  service_presets: &["deepseek_fetch"],
  model_override: false,
  permission: Permission::WebFetch,
  specification: || fetch::specification(NAME, SUMMARY),
  examples: fetch::examples,
  parse: fetch::parse,
};
