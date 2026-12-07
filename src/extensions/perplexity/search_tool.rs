use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "perplexity_search";
const SUMMARY: &str = "perplexity web search";

pub const REGISTRATION: Registration = Registration {
  extension: "perplexity",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["perplexity_search"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification_with_recency(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse_with_recency,
};
