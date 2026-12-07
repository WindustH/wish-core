use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "minimax_search";
const SUMMARY: &str = "minimax web search";

pub const REGISTRATION: Registration = Registration {
  extension: "minimax",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["minimax_coding_plan_search"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse,
};
