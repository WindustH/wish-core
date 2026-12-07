use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "serper_search";
const SUMMARY: &str = "serper web search";

pub const REGISTRATION: Registration = Registration {
  extension: "serper",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["serper"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification_with_recency(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse_with_recency,
};
