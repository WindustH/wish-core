use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "jina_search";
const SUMMARY: &str = "jina web search";

pub const REGISTRATION: Registration = Registration {
  extension: "jina",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["jina"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse,
};
