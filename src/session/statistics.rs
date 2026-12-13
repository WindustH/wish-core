//! Persisted observations of logical model calls. Counts belong to a call, not each message.
mod calls;
use crate::{
  protocol::{StopReason, Usage},
  session::GenerationId,
  utils::time::Timestamp,
};

/// Local to one session; never reused, including across run invocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ModelCallId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ModelCallStatus {
  Running,
  /// A complete protocol response was received; it need not have been accepted into context.
  Completed,
  Interrupted,
  Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ModelCallPurpose {
  #[default]
  Conversation,
  CompactionSummary,
  UpstreamCompaction,
  CompactionTranslation,
}

/// One logical call, including retries performed internally by ModelCaller.
/// A Running record after restart has an unknown outcome; it must not be automatically retried.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ModelCallRecord {
  pub id: ModelCallId,
  pub purpose: ModelCallPurpose,
  pub generation: GenerationId,
  pub model: String,
  pub stream: bool,
  /// Active-generation prefix used to construct the request.
  pub input_entry_count: u64,
  /// Disambiguates older conversation records that included the request-only instruction.
  #[serde(default)]
  input_entry_count_is_exact: bool,
  pub started_at: Timestamp,
  /// First decoded stream event, not the first network byte or necessarily first text token.
  /// Buffered responses do not have an event timestamp.
  pub first_event_at: Option<Timestamp>,
  pub finished_at: Option<Timestamp>,
  /// Monotonic duration of the caller invocation, including stream consumption.
  pub elapsed_ms: Option<u64>,
  pub status: ModelCallStatus,
  /// Missing fields remain None. Cumulative stream updates replace previous usage.
  pub usage: Usage,
  /// Input size reported by the last completed physical request in this logical call.
  /// Unlike `usage.input_tokens`, this is not summed across output continuations.
  pub last_request_input_tokens: Option<u64>,
  /// Fallback estimate of that same physical request, for subsequent estimate calibration.
  pub last_request_estimated_tokens: Option<u64>,
  pub stop_reason: Option<StopReason>,
  /// Native recovery attempts scheduled, separate from usage and application output continuation.
  #[serde(default)]
  pub stream_recoveries: u32,
}

#[derive(Default)]
pub(crate) struct CallObservation {
  pub first_event_at: Option<Timestamp>,
  pub finished_at: Option<Timestamp>,
  pub elapsed_ms: Option<u64>,
  pub usage: Usage,
  pub last_request_input_tokens: Option<u64>,
  pub last_request_estimated_tokens: Option<u64>,
  pub stop_reason: Option<StopReason>,
  pub stream_recoveries: u32,
}
impl CallObservation {
  /// Marks the call finished now, `started` being when the caller was first asked.
  pub(crate) fn finish(&mut self, started: std::time::Instant) {
    self.finished_at = Some(Timestamp::now());
    self.elapsed_ms = Some(started.elapsed().as_millis().min(u64::MAX as u128) as u64);
  }
}
