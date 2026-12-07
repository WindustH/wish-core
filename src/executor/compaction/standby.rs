//! Standby summaries: closed spans of the active context summarized ahead of a cutover, into the
//! standby generation the cutover then builds on. A run keeps at most one in flight beside its work
//! ([`StandbySummarizer`]); a cutover summarizes remaining spans in bounded batches ([`catch_up`]).
use super::{
  Failure, check_cancelled, collect_assistant_content, constrain_text_call, count_kept_prefix,
  estimate, measure,
  trigger::{UsageReading, read_usage},
};
use crate::executor::{
  ExecutionControl,
  model::{ContinuationBudget, ModelCaller, ModelResult, execute_model},
  observe::{deliver_new_events, record_and_deliver},
};
use crate::{
  protocol::{
    ContentBlock, Message, Request, Response,
    model_use::{
      context::find_replay_unit_boundaries, stream::IncompleteReason, tool::tool_result_text,
    },
  },
  session::{
    EntryRequest, GenerationId, RunOutcome, Session, SessionError, SessionEvent, SessionState,
    TokenMeasurement, statistics::CallObservation,
  },
  utils::time::Timestamp,
};
use futures_util::{
  future::{BoxFuture, Either, join_all, select},
  pin_mut,
};
use std::future::Future;

/// A span to summarize, and the call that summarizes it.
struct StandbySummaryPlan {
  summary_request: Request,
  budget: ContinuationBudget,
  /// Active entries the summary request repeats before its instruction.
  input_entry_count: u64,
  generation: GenerationId,
  start: u64,
  end: u64,
  measurement: TokenMeasurement,
}
impl StandbySummaryPlan {
  /// The event that announces this summary.
  fn started_event(&self) -> SessionEvent {
    SessionEvent::CompactionSummaryStarted {
      source_start: self.start,
      source_end: self.end,
      measurement: self.measurement,
    }
  }
}

/// A summary written, not yet committed.
struct StandbySummaryResult {
  input_entry_count: u64,
  generation: GenerationId,
  start: u64,
  end: u64,
  summary: Message,
  response: Response,
  observation: CallObservation,
}

/// How a summary call ended.
type SummaryOutcome = Result<StandbySummaryResult, Failure>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Planning {
  Standby,
  Cutover,
}

/// Plans the next speculative span, or up to two consecutive spans for cutover. Start at the
/// first unsummarized entry; a later span starts where the previous one ends.
async fn plan_standby_summaries(
  caller: &impl ModelCaller,
  session: &Session,
  control: &ExecutionControl,
  planning: Planning,
) -> Result<Vec<StandbySummaryPlan>, Failure> {
  let budget = session.get_config().run.budget;
  let (limit, segments, output_tokens) = match planning {
    Planning::Standby => {
      (1, budget.speculative_summary_segments, budget.speculative_summary_output_tokens)
    }
    Planning::Cutover => {
      (2, budget.mandatory_summary_segments, budget.mandatory_summary_output_tokens)
    }
  };
  let budget = ContinuationBudget::Summary { segments, output_tokens };
  let Some(config) = session.get_config().compaction.clone() else {
    return Ok(Vec::new());
  };
  if caller.supports_upstream_compaction() || control.is_cancelled() {
    return Ok(Vec::new());
  }
  let UsageReading { active, context, last_call, calibration } = read_usage(session)?;
  let messages = &context.messages;
  let fixed = count_kept_prefix(messages);
  let standby = session.get_standby_generation()?;
  let processed = standby
    .summarized_end(&active)
    .map(|end| end as usize)
    .unwrap_or((active.compaction_cursor as usize).max(fixed));
  let eligible =
    last_call.as_ref().map_or(0, |call| call.observed_entry_count() as usize).min(messages.len());
  let mut plans = Vec::new();
  if eligible <= processed {
    return Ok(plans);
  }
  let eligible = messages[processed..eligible]
    .iter()
    .position(|message| matches!(message, Message::UpstreamCompaction { .. }))
    .map(|offset| processed + offset)
    .unwrap_or(eligible);
  if eligible <= processed {
    return Ok(plans);
  }
  let boundaries = find_replay_unit_boundaries(messages)?;
  let Some(first_end) = boundaries.iter().copied().find(|end| *end > processed && *end <= eligible)
  else {
    return Ok(plans);
  };
  // Do not count small tails, even during cutover.
  let last_end = boundaries.iter().copied().rfind(|end| *end <= eligible).unwrap();
  let pending = build_span_request(&context.settings, &messages[processed..last_end]);
  // A whole-conversation ratio can dilute the framing cost of this standalone span.
  // Use it to raise the admission estimate, never to suppress a locally eligible span.
  if config
    .estimator
    .estimate_request(&pending)
    .max(estimate(&config, &pending, calibration).tokens)
    < config.segment_tokens
  {
    return Ok(plans);
  }
  let span = build_span_request(&context.settings, &messages[processed..first_end]);
  // Only cutover counts the first complete span to calibrate larger probes. Speculative
  // planning runs before the next model/tool action: even a span that will be skipped
  // must not project images or await a provider count and its retries here.
  let measured = match planning {
    Planning::Standby => estimate(&config, &span, calibration),
    Planning::Cutover => measure(caller, control, &config, &span, calibration).await?,
  };
  let calibration =
    if matches!(measured.source, crate::session::TokenMeasurementSource::ProviderCount) {
      let local = config.estimator.estimate_request(&span);
      (local > 0).then(|| measured.tokens as f64 / local as f64).or(calibration)
    } else {
      calibration
    };
  let mut start = processed;
  for end in boundaries.into_iter().filter(|end| *end > processed && *end <= eligible) {
    check_cancelled(control)?;
    let measurement = if start == processed && end == first_end {
      measured
    } else {
      let span_request = build_span_request(&context.settings, &messages[start..end]);
      estimate(&config, &span_request, calibration)
    };
    if measurement.tokens < config.segment_tokens {
      continue;
    }
    if planning == Planning::Standby
      && session.failed_standby_spans.contains(&(active.id, start as u64, end as u64))
    {
      // Leave the cursor where it is. A later boundary may produce a different span;
      // cutover can explicitly retry the same one.
      break;
    }
    let mut summary_request = build_summary_request(&context, eligible, start, end);
    constrain_text_call(caller, &mut summary_request);
    budget.cap_summary_request(caller, &mut summary_request);
    plans.push(StandbySummaryPlan {
      summary_request,
      budget,
      input_entry_count: eligible as u64,
      generation: active.id,
      start: start as u64,
      end: end as u64,
      measurement,
    });
    if plans.len() == limit {
      break;
    }
    start = end;
  }
  Ok(plans)
}

/// Makes the summary call of `plan`, with its own limit on output-limit continuations.
async fn execute_standby_summary(
  caller: &impl ModelCaller,
  control: &ExecutionControl,
  plan: StandbySummaryPlan,
) -> SummaryOutcome {
  let (result, observation) =
    execute_model(caller, &plan.summary_request, control, None, None, plan.budget, &mut |_| {})
      .await;
  let response = match result {
    ModelResult::Complete(response, _) => response,
    ModelResult::Interrupted(_) => return Err(Failure::Outcome(RunOutcome::Interrupted)),
    // A summary keeps nothing of a stream that failed: the error that ended it is the failure.
    ModelResult::Failed(RunOutcome::StreamFailed(partial)) => {
      if let IncompleteReason::Failed(error) = &partial.reason {
        return Err(error.clone().into());
      }
      // Exhausting the bounded continuation budget is a normal failure, not an
      // impossible stream state. Leave the active context untouched.
      return Err(Failure::Outcome(RunOutcome::StreamFailed(partial)));
    }
    ModelResult::Failed(outcome) => return Err(Failure::Outcome(outcome)),
  };
  let content = collect_assistant_content(&response, "summary").map_err(Failure::Outcome)?;
  check_cancelled(control)?;
  Ok(StandbySummaryResult {
    input_entry_count: plan.input_entry_count,
    generation: plan.generation,
    start: plan.start,
    end: plan.end,
    summary: Message::User { metadata: Default::default(), content },
    response,
    observation,
  })
}

/// Appends a written summary to the standby, unless the active generation changed meanwhile.
fn commit_standby_summary(
  session: &mut Session,
  result: StandbySummaryResult,
  delivered: &mut u64,
  observe: &mut (impl FnMut(&SessionEvent) + Send),
) -> Result<(), SessionError> {
  let active = session.get_active_generation()?;
  if active.id != result.generation {
    return Ok(());
  }
  let call =
    session.record_completed_compaction_call(result.observation, result.input_entry_count)?;
  session.append_standby_summary(
    result.generation,
    result.start,
    result.end,
    result.summary,
    result.response,
    call,
  )?;
  deliver_new_events(session, delivered, observe)
}

const MAX_CATCH_UP_BATCHES: usize = 4;

/// Summarizes up to eight remaining spans, two at a time, for a cutover. Each request repeats the
/// same prefix and names its own span. They commit in order; a failure keeps the spans committed
/// before it. The cutover then trims the candidate, including any raw tail we didn't summarize.
pub(super) async fn catch_up(
  caller: &impl ModelCaller,
  session: &mut Session,
  control: &ExecutionControl,
  delivered: &mut u64,
  observe: &mut (impl FnMut(&SessionEvent) + Send),
) -> Result<(), Failure> {
  for _ in 0..MAX_CATCH_UP_BATCHES {
    let plans = plan_standby_summaries(caller, session, control, Planning::Cutover).await?;
    if plans.is_empty() {
      break;
    }
    for plan in &plans {
      caller.validate_request(&plan.summary_request).await?;
    }
    let started_at = Timestamp::now();
    session.record_events(plans.iter().map(|plan| (started_at, plan.started_event())).collect())?;
    deliver_new_events(session, delivered, observe)?;
    let results =
      join_all(plans.into_iter().map(|plan| execute_standby_summary(caller, control, plan))).await;
    for result in results {
      commit_standby_summary(session, result?, delivered, observe)?;
    }
  }
  Ok(())
}

const SUMMARY_EXCERPT_CHARS: usize = 240;

/// Replay the observed conversation prefix and the current request-only instruction for prompt
/// caching, then name the span to summarize by its first and last entries. Tool declarations,
/// reasoning and cache settings stay intact; the caller
/// constrains tool selection separately so a summary cannot continue the task.
fn build_summary_request(
  context: &EntryRequest,
  prefix: usize,
  start: usize,
  end: usize,
) -> Request {
  let conversation = &context.messages;
  let describe = |position: usize| {
    let (kind, excerpt) = describe_entry(&conversation[position])?;
    let same = |message: &Message| {
      describe_entry(message).is_some_and(|(other, text)| other == kind && text == excerpt)
    };
    // The locator refers to visible occurrences; the request-only prefix can be a match too,
    // although it is never itself a span boundary.
    let leading = usize::from(context.instruction().is_some_and(same));
    let occurrence =
      leading + conversation[..=position].iter().filter(|message| same(message)).count();
    let total = leading + conversation[..prefix].iter().filter(|message| same(message)).count();
    let excerpt = serde_json::to_string(&excerpt).expect("a string serializes");
    Some(if total > 1 {
      format!(
        "the {kind} entry whose visible excerpt is {excerpt} (occurrence {occurrence} of {total} with that excerpt)"
      )
    } else {
      format!("the {kind} entry whose visible excerpt is {excerpt}")
    })
  };
  let first =
    (start..end).find_map(describe).unwrap_or_else(|| "the first unsummarized entry".into());
  let last = (start..end).rev().find_map(describe).unwrap_or_else(|| first.clone());
  let instruction = format!(
    "Produce compact replacement context for one span of the conversation above.\n\nStart at {first}. Stop after {last}.\n\nPreserve goals, constraints, decisions, useful facts, tool outcomes and unfinished work that later development needs. Do not summarize or restate entries before the start boundary or after the end boundary. Do not call tools or continue the task. Return only the replacement summary."
  );
  let prompt = Message::User {
    metadata: serde_json::json!({"source":"wish_request_compaction","instruction_title":"上下文压缩指令"}),
    content: vec![ContentBlock::Text { text: instruction }],
  };
  let mut request = context.request_with(conversation[..prefix].iter().cloned().chain([prompt]));
  // A summary can run long. Stream it so the first-byte deadline covers only upstream admission.
  request.stream = true;
  request
}

/// The kind and whitespace-normalized opening of an entry the model can see.
fn describe_entry(message: &Message) -> Option<(&'static str, String)> {
  let text = |content: &[ContentBlock]| {
    content
      .iter()
      .map(|block| match block {
        ContentBlock::Text { text } => text.as_str(),
        ContentBlock::Image { .. } | ContentBlock::ImageRef { .. } => "[image]",
      })
      .collect::<Vec<_>>()
      .join(" ")
  };
  let (kind, raw) = match message {
    Message::User { content, .. } => ("user", text(content)),
    Message::Assistant { content, .. } => ("assistant", text(content)),
    Message::System { content, .. } | Message::Developer { content, .. } => {
      ("instruction", text(content))
    }
    Message::ToolUse { name, arguments, .. } => ("tool call", format!("{name} {arguments}")),
    Message::ToolResult { name, content, .. } => {
      ("tool result", format!("{name} {}", tool_result_text(content)))
    }
    Message::Reasoning { .. } | Message::UpstreamCompaction { .. } => return None,
  };
  let excerpt: String = raw
    .split_whitespace()
    .collect::<Vec<_>>()
    .join(" ")
    .chars()
    .take(SUMMARY_EXCERPT_CHARS)
    .collect();
  (!excerpt.is_empty()).then_some((kind, excerpt))
}

/// A span flattened into one message, only to measure it against `segment_tokens`.
fn build_span_request(original: &Request, messages: &[Message]) -> Request {
  let mut blocks = Vec::new();
  for message in messages {
    let (role, content) = match message {
      Message::User { content, .. } => ("user", content.clone()),
      Message::Assistant { content, .. } => ("assistant", content.clone()),
      Message::System { content, .. } | Message::Developer { content, .. } => {
        ("instruction", content.clone())
      }
      Message::Reasoning { plaintext, .. } => {
        ("reasoning", vec![ContentBlock::Text { text: plaintext.clone() }])
      }
      Message::ToolUse { name, arguments, .. } => {
        ("tool call", vec![ContentBlock::Text { text: format!("{name}: {arguments}") }])
      }
      Message::ToolResult { name, content, .. } => (
        "tool result",
        vec![ContentBlock::Text { text: format!("{name}: {}", tool_result_text(content)) }],
      ),
      Message::UpstreamCompaction { .. } => {
        ("opaque context", vec![ContentBlock::Text { text: "[opaque upstream context]".into() }])
      }
    };
    blocks.push(ContentBlock::Text { text: format!("[{role}]\n") });
    blocks.extend(content);
  }
  Request {
    stream: true,
    model: original.model.clone(),
    conversation: vec![Message::User { metadata: Default::default(), content: blocks }],
    tools: Vec::new(),
    tool_choice: None,
    max_output_tokens: original.max_output_tokens,
    reasoning: original.reasoning.clone(),
    cache: None,
  }
}

/// What a wait for the summary in flight ended with.
pub(in crate::executor) enum StandbyWait {
  /// The summary, if there was one, is settled.
  Settled,
  /// The run was cancelled first; the summary is dropped.
  Cancelled,
  /// Input was queued; the summary is still in flight.
  Input,
}

/// The standby summary a run prepares beside its work: at most one in flight, polled in the run's
/// own task beside the next model call or tool batch, and settled before the run returns.
pub(in crate::executor) struct StandbySummarizer<'a, C> {
  caller: &'a C,
  control: &'a ExecutionControl,
  // Stop opportunistic submissions after a transient failure; mandatory cutover is independent.
  paused: bool,
  in_flight: Option<BoxFuture<'a, FinishedSummary>>,
}
impl<'a, C: ModelCaller> StandbySummarizer<'a, C> {
  pub fn new(caller: &'a C, control: &'a ExecutionControl) -> Self {
    Self { caller, control, paused: false, in_flight: None }
  }

  /// Drops the summary in flight, prepared for settings the session no longer has.
  pub fn discard(&mut self) {
    self.in_flight = None;
  }

  /// Plans the next span and starts its summary, when none is in flight. Nothing starts on a
  /// caller that compacts upstream or in a cancelled run, and a planning failure is skipped: the
  /// summary is speculative.
  pub async fn start_next(
    &mut self,
    session: &mut Session,
    delivered: &mut u64,
    observe: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> Result<(), SessionError> {
    if self.paused
      || self.in_flight.is_some()
      || session.get_config().compaction.is_none()
      || self.caller.supports_upstream_compaction()
      || self.control.is_cancelled()
    {
      return Ok(());
    }
    let Ok(mut plans) =
      plan_standby_summaries(self.caller, session, self.control, Planning::Standby).await
    else {
      return Ok(());
    };
    let Some(plan) = plans.pop() else { return Ok(()) };
    let span = (plan.generation, plan.start, plan.end);
    record_and_deliver(session, delivered, observe, plan.started_event())?;
    let (caller, control) = (self.caller, self.control);
    self.in_flight = Some(Box::pin(async move {
      let outcome = match caller.validate_request(&plan.summary_request).await {
        Ok(()) => execute_standby_summary(caller, control, plan).await,
        Err(error) => Err(error.into()),
      };
      FinishedSummary { span, outcome }
    }));
    Ok(())
  }

  /// Drives `work` beside the summary in flight, both polled in this task: the work's output, and
  /// the summary if it finished first. A summary still in flight when the work ends stays so.
  pub async fn beside<T>(&mut self, work: impl Future<Output = T>) -> (T, Option<FinishedSummary>) {
    let Some(mut task) = self.in_flight.take() else {
      return (work.await, None);
    };
    pin_mut!(work);
    match select(task.as_mut(), work.as_mut()).await {
      Either::Left((summary, _)) => {
        self.paused |= summary.transient_failure();
        (work.await, Some(summary))
      }
      Either::Right((output, _)) => {
        self.in_flight = Some(task);
        (output, None)
      }
    }
  }

  /// Awaits the summary in flight, if any, and settles it.
  pub async fn settle(
    &mut self,
    session: &mut Session,
    delivered: &mut u64,
    observe: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> Result<StandbyWait, SessionError> {
    let Some(task) = self.in_flight.take() else {
      return Ok(StandbyWait::Settled);
    };
    match self.control.run_until_cancelled(task).await {
      Some(summary) => {
        self.paused |= summary.transient_failure();
        summary.settle(session, delivered, observe)?;
        Ok(StandbyWait::Settled)
      }
      None => Ok(StandbyWait::Cancelled),
    }
  }

  /// Waits out the summary in flight once the conversation has finished. While the session is
  /// idle, input queued meanwhile ends the wait at once, the summary still in flight, so the run
  /// collects the input and goes on beside its next action.
  pub async fn wait_after_finish(
    &mut self,
    session: &mut Session,
    delivered: &mut u64,
    observe: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> Result<StandbyWait, SessionError> {
    let control = self.control;
    if let (Some(task), SessionState::Idle) = (self.in_flight.as_mut(), session.get_state()) {
      // Watch before looking at the queue, so input queued in between is not missed.
      let mut arrivals = session.watch_input_arrivals();
      if session.has_queued_input()? {
        return Ok(StandbyWait::Input);
      }
      let cancelled = control.wait_for_cancellation();
      let arrived = arrivals.changed();
      pin_mut!(cancelled, arrived);
      let summary = match select(task.as_mut(), select(cancelled, arrived)).await {
        Either::Left((summary, _)) => Some(summary),
        Either::Right((Either::Right(_), _)) => return Ok(StandbyWait::Input),
        // Cancellation is settled below, as for a summary awaited without input in view.
        Either::Right((Either::Left(_), _)) => None,
      };
      if let Some(summary) = summary {
        self.in_flight = None;
        self.paused |= summary.transient_failure();
        summary.settle(session, delivered, observe)?;
        return Ok(StandbyWait::Settled);
      }
    }
    self.settle(session, delivered, observe).await
  }
}

/// A summary that finished beside the run's work, to settle once the work no longer holds the
/// session.
pub(in crate::executor) struct FinishedSummary {
  span: (GenerationId, u64, u64),
  outcome: SummaryOutcome,
}
impl FinishedSummary {
  fn transient_failure(&self) -> bool {
    matches!(&self.outcome, Err(Failure::Outcome(outcome)) if !deterministic_summary_failure(outcome))
  }
  pub fn settle(
    self,
    session: &mut Session,
    delivered: &mut u64,
    observe: &mut (impl FnMut(&SessionEvent) + Send),
  ) -> Result<(), SessionError> {
    match self.outcome {
      Ok(result) => commit_standby_summary(session, result, delivered, observe),
      Err(Failure::Session(error)) => Err(error),
      Err(Failure::Outcome(outcome)) => {
        if deterministic_summary_failure(&outcome) {
          let (generation, start, _) = self.span;
          // Only the first still-unsummarized span can be scheduled again. Do not
          // accumulate keys for earlier generations or already committed prefixes.
          session.failed_standby_spans.retain(|&(g, s, _)| g == generation && s == start);
          session.failed_standby_spans.insert(self.span);
        }
        record_and_deliver(
          session,
          delivered,
          observe,
          SessionEvent::CompactionSummaryFailed { outcome },
        )
      }
    }
  }
}

/// Request/content failures for which repeating the same background span is wasted work.
/// Transport, credentials, cooldown and interruption are not properties of the span.
fn deterministic_summary_failure(outcome: &RunOutcome) -> bool {
  use crate::protocol::{StopReason, error::Error};
  match outcome {
    RunOutcome::Failed(error)
      if error.account_failure().is_some()
        || error.get_retry_after_ms().is_some()
        || error.is_retryable() =>
    {
      false
    }
    RunOutcome::Failed(error) => {
      error.is_context_length_exceeded()
        || matches!(
          error,
          Error::Build(_)
            | Error::Unsupported { .. }
            | Error::Malformed(_)
            | Error::Upstream { status: Some(400 | 413 | 415 | 422), .. }
        )
    }
    RunOutcome::StreamFailed(partial) => matches!(partial.reason, IncompleteReason::OutputLimit),
    RunOutcome::ModelStopped(response) => matches!(
      response.stop_reason,
      StopReason::ContentFilter
        | StopReason::ContextLengthExceeded
        | StopReason::MaxOutputLengthExceeded
        | StopReason::MalformedToolUse
    ),
    _ => false,
  }
}
