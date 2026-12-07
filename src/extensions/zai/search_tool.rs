use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "zai_search";
const SUMMARY: &str = "zai web search";

pub const REGISTRATION: Registration = Registration {
  extension: "zai",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["zai_search"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse,
};
