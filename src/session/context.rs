//! Active/standby context, request construction and context validation.
mod compaction;
mod generation;
mod request;
mod validation;

pub use compaction::{
  CompactionConfig, CompactionReason, ContextChange, TokenEstimator, TokenMeasurement,
  TokenMeasurementSource,
};
pub use generation::{Generation, GenerationId, GenerationStatus};
pub use request::EntryRequest;
pub(super) use validation::{is_input, is_valid_tool_use, validate_tool_pairs};

mod view;
pub use view::{CommitMode, Context, ContextSnapshot};
