//! Persistent sessions: state transitions, context, history and transactional storage.
mod config;
mod context;
mod custom_instructions;
mod error;
pub mod history;
mod last_run;
mod lifecycle;
mod machine;
mod persistence;
mod queue;
mod reader;
pub mod resources;
mod restore;
pub mod statistics;
mod tool;

pub use crate::storage::{ChatRunOutcome, LastRun};
pub use config::SettingsCommit;
pub use config::{RunBudget, RunOptions};
pub use config::{SessionConfig, ToolMode};
pub(crate) use context::EntryRequest;
pub use context::{
  CommitMode, CompactionConfig, CompactionReason, Context, ContextSnapshot, Generation,
  GenerationId, GenerationStatus, TokenEstimator, TokenMeasurement, TokenMeasurementSource,
};
pub use custom_instructions::{
  CustomInstructions, MAX_BYTES as MAX_CUSTOM_INSTRUCTIONS, legacy_metadata,
};
pub use error::SessionError;
pub use history::{
  Entry, EntryId, EntryOrigin, EventId, HistoryItem, HistoryRecord, InputMode, SessionEvent,
};
pub use lifecycle::InitialContent;
pub(crate) use machine::SessionAction;
pub use machine::{RunOutcome, SessionPhase, SessionState};
pub use queue::SessionSender;
pub use reader::{GenerationStructure, RecentMessage, SessionReader};
pub use restore::RestoreSession;
pub use tool::{ToolCall, ToolOutcome};

use crate::storage::{OwnerGuard, Storage};
use persistence::SessionRecord;

/// A single running owner backed by transactional storage. Other tasks use a `SessionSender` to
/// queue input and a `SessionReader` to read.
pub struct Session {
  storage: Storage,
  key: String,
  _owner: OwnerGuard,
  arrivals: queue::InputArrivals,
  queue_size: std::sync::Arc<queue::QueueSize>,
  reader: SessionReader,
  record: SessionRecord,
  legacy_instructions_ambiguous: bool,
  // An operation receives one exact pending entry, never permission to consume later Q arrivals.
  deferred_input: Option<EntryId>,
  // A scheduling hint for this live owner, not a durable ban on manual compaction.
  pub(crate) failed_standby_spans: std::collections::HashSet<(GenerationId, u64, u64)>,
}

mod tool_input;
pub use tool_input::ToolInput;
