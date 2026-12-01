//! Client identity shared by the Codex catalog and conversation endpoints.

macro_rules! codex_cli {
  ($originator:literal, $version:literal) => {
    pub(crate) const ORIGINATOR: &str = $originator;
    pub(crate) const CLIENT_VERSION: &str = $version;
    pub(crate) const USER_AGENT: &str = concat!($originator, "/", $version);
  };
}
codex_cli!("codex_cli_rs", "0.172.0");

pub(crate) const CONVERSATION_HEADERS: [&str; 3] =
  ["session-id", "thread-id", "x-client-request-id"];
