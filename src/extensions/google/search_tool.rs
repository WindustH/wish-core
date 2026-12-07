use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "google_search";
const SUMMARY: &str = "google web search";

pub const REGISTRATION: Registration = Registration {
  extension: "google",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["google_antigravity_search"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification_with_recency(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse_with_recency,
};
