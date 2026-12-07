use crate::extensions::{
  catalog::{Permission, Registration},
  web_tool::search,
};

const NAME: &str = "metaso_search";
const SUMMARY: &str = "metaso web search";

pub const REGISTRATION: Registration = Registration {
  extension: "metaso",
  name: NAME,
  summary: SUMMARY,
  tags: &["web", "search"],
  service_presets: &["metaso"],
  model_override: false,
  permission: Permission::WebSearch,
  specification: || search::specification(NAME, SUMMARY),
  examples: search::examples,
  parse: search::parse,
};
