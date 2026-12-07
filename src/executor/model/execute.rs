//! One logical model call: segments sent until one ends other than at the output limit, each
//! answered buffered or streamed. Stream events reach the observer live, renumbered across
//! segments; the call's observation is kept for its record. Nothing here touches the session.
use super::continuation::{Continuation, SegmentObservation, combine_usage};
use super::{CallResponse, ModelCaller, ModelStream};
use crate::executor::ExecutionControl;
use crate::session::{RunOutcome, SessionEvent, TokenEstimator, statistics::CallObservation};
use crate::{
  protocol::error::Error,
  protocol::{
    Request, Response, StopReason, StreamAccumulator, StreamEvent,
    model_use::stream::{PartialResponse, StreamEnd, StreamFinalization, ToolExecutionState},
  },
  utils::time::Timestamp,
};

/// How a logical model call ended.
pub(in crate::executor) enum ModelResult {
  Complete(Response, bool),
  Interrupted(PartialResponse),
  Failed(RunOutcome),
}

/// The continuation policy for a logical call; neither policy changes reported usage.
#[derive(Clone, Copy)]
pub(in crate::executor) enum ContinuationBudget {
  Conversation,
  Summary { segments: u32, output_tokens: u64 },
}
impl ContinuationBudget {
  /// Tighten a known cap before validating the first summary request. An implicit provider
  /// default stays implicit, since sending a new cap could actually raise it.
  pub fn cap_summary_request(self, caller: &impl ModelCaller, request: &mut Request) {
    if let Self::Summary { output_tokens, .. } = self {
      tighten_output_cap(caller, request, output_tokens);
    }
  }
}

fn tighten_output_cap(caller: &impl ModelCaller, request: &mut Request, remaining: u64) {
  if let Some(limit) = request.max_output_tokens {
    let limit = limit.min(remaining);
    request.max_output_tokens = caller
      .get_model_use_protocol()
      .map_or(Some(limit), |protocol| protocol.output_token_limit(limit));
  }
}

/// Calls the model for `request`, continuing past output limits, and returns how the call ended
/// with its observation. `estimator` estimates each completed request, to calibrate later
/// estimates by; without one nothing is estimated.
pub(in crate::executor) async fn execute_model(
  model_caller: &impl ModelCaller,
  request: &Request,
  control: &ExecutionControl,
  generation: Option<usize>,
  estimator: Option<TokenEstimator>,
  budget: ContinuationBudget,
  observe: &mut (impl FnMut(&SessionEvent) + Send),
) -> (ModelResult, CallObservation) {
  let started = std::time::Instant::now();
  let mut continuation = Continuation::new(request);
  let mut first_event_at = None;
  let mut last_request_input_tokens = None;
  let mut last_request_estimated_tokens = None;
  let mut segments = 0;
  let (max_segments, mut remaining_output) = match budget {
    ContinuationBudget::Conversation => (8, 262_144u64),
    ContinuationBudget::Summary { segments, output_tokens } => (segments, output_tokens),
  };
  let mut stream_recoveries = 0u32;
  loop {
    segments += 1;
    let mut observation = continuation.observe_next_segment();
    let mut result = call_segment(
      model_caller,
      &continuation.request,
      generation.filter(|_| segments == 1),
      control,
      &mut observation,
      observe,
    )
    .await;
    stream_recoveries = stream_recoveries.saturating_add(observation.stream_recoveries);
    first_event_at = first_event_at.or(observation.first_event_at);
    continuation.next_index = observation.next_index;
    let usage = combine_usage(continuation.usage, observation.usage);
    if matches!(result, SegmentResult::Complete(_) | SegmentResult::OutputLimited(_)) {
      last_request_input_tokens = observation.initial_input.or(observation.usage.input_tokens);
      last_request_estimated_tokens =
        estimator.map(|estimator| estimator.estimate_request(&continuation.request));
    }
    if let SegmentResult::OutputLimited(partial) = result {
      let is_summary = matches!(budget, ContinuationBudget::Summary { .. });
      let spent = match observation.usage.output_tokens.filter(|tokens| *tokens > 0) {
        Some(tokens) => tokens,
        // Missing usage must not buy another summary segment for free. Charge its requested
        // cap, or the entire remainder if no cap could be sent or thinking can lift it.
        None if is_summary && continuation.request.reasoning.is_none() => continuation
          .request
          .max_output_tokens
          .filter(|limit| *limit > 0)
          .unwrap_or(remaining_output),
        None if is_summary => remaining_output,
        None => 0,
      };
      let spent = spent.max(observation.usage.reasoning_tokens.unwrap_or_default());
      remaining_output = remaining_output.saturating_sub(spent);
      if segments >= max_segments || remaining_output == 0 {
        result = SegmentResult::Failed(RunOutcome::StreamFailed(Box::new(partial)));
      } else {
        continuation.append_cut_output(partial.get_continuation_messages());
        if is_summary {
          tighten_output_cap(model_caller, &mut continuation.request, remaining_output);
        }
        continuation.usage = Some(usage);
        continue;
      }
    }

    match &mut result {
      SegmentResult::Complete(response) => {
        continuation.messages.append(&mut response.messages);
        response.messages = continuation.messages;
        response.usage = usage;
      }
      SegmentResult::Interrupted(partial) => {
        partial.prepend_replay_messages(continuation.messages);
        partial.usage = usage;
      }
      SegmentResult::Failed(RunOutcome::StreamFailed(partial)) => {
        partial.prepend_replay_messages(continuation.messages);
        partial.usage = usage;
      }
      _ => {}
    }
    observation.call.stream_recoveries = stream_recoveries;
    observation.call.first_event_at = first_event_at;
    observation.call.usage = usage;
    observation.call.last_request_input_tokens = last_request_input_tokens;
    observation.call.last_request_estimated_tokens = last_request_estimated_tokens;
    observation.call.finish(started);
    let result = match result {
      SegmentResult::Complete(response) => {
        ModelResult::Complete(response, segments == 1 && stream_recoveries == 0)
      }
      SegmentResult::Interrupted(partial) => ModelResult::Interrupted(partial),
      SegmentResult::Failed(outcome) => ModelResult::Failed(outcome),
      SegmentResult::OutputLimited(_) => unreachable!("handled within the model executor"),
    };
    return (result, observation.call);
  }
}

enum SegmentResult {
  Complete(Response),
  OutputLimited(PartialResponse),
  Interrupted(PartialResponse),
  Failed(RunOutcome),
}

async fn call_segment(
  model_caller: &impl ModelCaller,
  request: &Request,
  generation: Option<usize>,
  control: &ExecutionControl,
  observation: &mut SegmentObservation,
  observe: &mut (impl FnMut(&SessionEvent) + Send),
) -> SegmentResult {
  match control
    .run_until_cancelled(Box::pin(async {
      match generation {
        Some(id) => model_caller.call_turn(request, id).await,
        None => model_caller.call(request).await,
      }
    }))
    .await
  {
    None => finalize_interruption(StreamAccumulator::new()),
    Some(Err(error)) => SegmentResult::Failed(RunOutcome::Failed(error)),
    Some(Ok(CallResponse::Complete(response))) => {
      observation.usage = response.usage;
      observation.stop_reason = Some(response.stop_reason);
      if response.stop_reason == StopReason::MaxOutputLengthExceeded {
        match PartialResponse::from_output_limit(*response, model_caller.get_model_use_protocol()) {
          Ok(partial) => SegmentResult::OutputLimited(partial),
          Err(error) => SegmentResult::Failed(RunOutcome::Failed(error)),
        }
      } else {
        SegmentResult::Complete(*response)
      }
    }
    Some(Ok(CallResponse::Stream(stream))) => {
      read_segment_stream(stream, control, observe, observation).await
    }
  }
}

fn finalize_interruption(accumulator: StreamAccumulator) -> SegmentResult {
  match accumulator.finalize(StreamEnd::Interrupted { tools: ToolExecutionState::NotStarted }) {
    Ok(StreamFinalization::Incomplete(partial)) => SegmentResult::Interrupted(*partial),
    Ok(StreamFinalization::Complete(_)) => unreachable!("interruption cannot complete a response"),
    Err(error) => SegmentResult::Failed(RunOutcome::Failed(error)),
  }
}
fn finalize_failed_stream(accumulator: StreamAccumulator, error: Error) -> SegmentResult {
  match accumulator.finalize(StreamEnd::Failed(error)) {
    Ok(StreamFinalization::Incomplete(partial)) => {
      SegmentResult::Failed(RunOutcome::StreamFailed(partial))
    }
    Ok(StreamFinalization::Complete(_)) => unreachable!("failed stream cannot complete a response"),
    Err(error) => SegmentResult::Failed(RunOutcome::Failed(error)),
  }
}

async fn read_segment_stream(
  mut stream: impl ModelStream,
  control: &ExecutionControl,
  observe: &mut (impl FnMut(&SessionEvent) + Send),
  observation: &mut SegmentObservation,
) -> SegmentResult {
  let mut accumulator = stream.create_accumulator();
  let result = async {
    loop {
      match control.run_until_cancelled(stream.next()).await {
        None => return finalize_interruption(accumulator),
        Some(Err(error)) => return finalize_failed_stream(accumulator, error),
        Some(Ok(None)) => break,
        Some(Ok(Some(event))) => {
          observation.first_event_at.get_or_insert(Timestamp::now());
          match &event {
            StreamEvent::Usage(usage) => observation.usage = *usage,
            StreamEvent::Recovering { attempt, .. } => observation.stream_recoveries = *attempt,
            StreamEvent::InputTokens { tokens } => observation.initial_input = Some(*tokens),
            StreamEvent::Stop(reason) => observation.stop_reason = Some(*reason),
            _ => {}
          }
          if let Err(error) = accumulator.feed(event.clone()) {
            return finalize_failed_stream(accumulator, error);
          }
          let event = match observation.map_event(event) {
            Ok(Some(event)) => SessionEvent::ModelStream(event),
            Ok(None) => continue,
            Err(error) => return finalize_failed_stream(accumulator, error),
          };
          observe(&event);
        }
      }
    }
    if control.is_cancelled() {
      return finalize_interruption(accumulator);
    }
    if observation.stop_reason == Some(StopReason::MaxOutputLengthExceeded) {
      return match accumulator.finish_output_limit() {
        Ok(partial) => SegmentResult::OutputLimited(partial),
        Err(error) => SegmentResult::Failed(RunOutcome::Failed(error)),
      };
    }
    match accumulator.finalize(StreamEnd::Complete) {
      Ok(StreamFinalization::Complete(response)) => SegmentResult::Complete(*response),
      Ok(StreamFinalization::Incomplete(_)) => unreachable!("complete finalization is strict"),
      Err(error) => SegmentResult::Failed(RunOutcome::Failed(error)),
    }
  }
  .await;
  stream.abort();
  result
}
