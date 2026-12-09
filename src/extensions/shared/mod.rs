//! Infrastructure reused by extensions; no application or tool orchestration.
mod artifact_destinations;
pub(crate) mod artifacts;
pub(crate) mod auth;
pub mod image_pixels;
pub mod images;
pub(crate) mod polling;
pub mod read;
pub(crate) mod read_budget;
pub(crate) mod urls;
pub mod web_fetch;
pub mod web_search;

pub mod read_codecs;

pub mod image_request;
pub mod operation;
