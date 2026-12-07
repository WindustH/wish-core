use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "deepseek_search";
const SUMMARY: &str = "deepseek web search";

pub const REGISTRATION: Registration = Registration {
  extension: "deepseek",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["deepseek_search"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification_with_recency(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse_with_recency,
};
