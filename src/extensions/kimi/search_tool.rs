use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "kimi_search";
const SUMMARY: &str = "kimi web search";

pub const REGISTRATION: Registration = Registration {
  extension: "kimi",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["kimi_code_search"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse,
};
