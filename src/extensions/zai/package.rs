//! Complete bundled extension registration: tools, optional runners and configuration defaults.
use crate::extensions::package::Package;
pub const PACKAGE: Package = Package {
  id: "zai",
  tools: &[&super::search_tool::REGISTRATION, &super::fetch_tool::REGISTRATION],
  images: &[],
  media: &[],
  search: &[&super::search::CODEC],
  fetch: &[&super::fetch::CODEC],
  presets: include_str!("presets.json"),
};

pub const CODING_CN: Package = Package {
  id: "zhipu_coding",
  tools: &[&super::coding_tools::CN_SEARCH, &super::coding_tools::CN_FETCH],
  images: &[],
  media: &[],
  search: &[],
  fetch: &[],
  presets: include_str!("coding-cn-presets.json"),
};
pub const CODING_GLOBAL: Package = Package {
  id: "zai_coding",
  tools: &[&super::coding_tools::GLOBAL_SEARCH, &super::coding_tools::GLOBAL_FETCH],
  images: &[],
  media: &[],
  search: &[],
  fetch: &[],
  presets: include_str!("coding-global-presets.json"),
};
