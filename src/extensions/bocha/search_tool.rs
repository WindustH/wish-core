use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "bocha_search";
const SUMMARY: &str = "bocha web search";

pub const REGISTRATION: Registration = Registration {
  extension: "bocha",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["bocha"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification_with_recency(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse_with_recency,
};
