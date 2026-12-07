use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "openai_search";
const SUMMARY: &str = "openai web search";

pub const REGISTRATION: Registration = Registration {
  extension: "openai",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["openai_codex_search"],
  model_override: true,
  permission: Permission::WebSearch,
  specification: || search::specification_with_recency(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse_with_recency,
};
