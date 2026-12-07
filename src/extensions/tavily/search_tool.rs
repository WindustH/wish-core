use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "tavily_search";
const SUMMARY: &str = "tavily web search";

pub const REGISTRATION: Registration = Registration {
  extension: "tavily",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["tavily_keyless", "tavily"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification_with_recency(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse_with_recency,
};
