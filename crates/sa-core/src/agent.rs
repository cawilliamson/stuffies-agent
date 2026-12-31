//! the turn loop, run on rig-agent.
//!
//! the engine that drives model calls, tool dispatch and cancellation is rig-agent's;
//! this module supplies the model adapter (`rig_model`), the tools as dynamic tools, and a
//! hook that writes the daemon's own events (`llm.delta`, `llm.reasoning`, `llm.completed`,
//! `turn.context`, `tool.requested`, `tool.completed`, `tool.failed`).

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use rig_agent::agent::{
    CompletionCallAction, CompletionCallEvent, DispatchAction, DispatchEvent,
    InvalidToolCallAction, InvalidToolCallContext, InvalidToolCallReason, ModelTurnAction,
    ModelTurnFinished, ObservationAction, OutcomeAction, OutcomeEvent, ReasoningDelta,
    RequestPatch, TextDelta,
};
use rig_agent::{AgentBuilder, AgentHook, HookContext};
use rig_core::completion::message::{ImageMediaType, ToolResultContent};
use rig_core::completion::prompt::{Section, SystemPrompt};
use rig_core::completion::AssistantContent;
use rig_core::tool::{ContextValue, DynamicTool, ToolContext, ToolExecutionError, ToolOutput};
use sa_proto::session::kinds;
use sa_proto::session::{Event, Usage};
use serde_json::{json, Value};

use crate::llm::{message, Provider, ToolCall, ToolSpec};
use crate::store::StoreError;

/// how often an in-flight turn checks for cancellation. short enough that escape feels
/// instant, long enough not to spin.
const CANCEL_POLL: std::time::Duration = std::time::Duration::from_millis(25);

/// a boxed, sendable future, so the tool trait stays object-safe without an async-trait dep.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// why a turn failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AgentError {
    /// the model endpoint failed.
    #[error("llm: {0}")]
    Llm(#[from] crate::llm::LlmError),
    /// the event log refused a write.
    #[error("store: {0}")]
    Store(#[from] StoreError),
    /// the turn was cancelled by the operator.
    #[error("cancelled")]
    Cancelled,
}

/// where the agent writes its events.
pub trait EventSink: Send + Sync {
    /// appends one event and returns its seq.
    fn append(&self, kind: &str, payload: &Value) -> Result<u64, StoreError>;
    /// whether the operator has asked the turn to stop.
    fn is_cancelled(&self) -> bool;

    /// the next message the operator sent while this turn was running, if any. the loop
    /// folds one in between model round-trips, so the agent can be redirected without
    /// losing its work.
    fn take_steering(&self) -> Option<String> {
        None
    }
}

/// what a tool produced. `exit_code` is set by tools that run a process, so the client can
/// show it rather than burying it in the output text.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ToolOutcome {
    /// what the tool printed or returned.
    pub output: String,
    /// the process exit code, for tools that run one.
    pub exit_code: Option<i32>,
    /// pictures the call produced. a tool that answers with an image answers with the image,
    /// not with a description of it, and the log keeps it so the next turn still has it.
    pub images: Vec<sa_proto::session::ImageAttachment>,
}

impl ToolOutcome {
    /// a tool result carrying `output`, no exit code and no images.
    #[must_use]
    pub fn new(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            exit_code: None,
            images: Vec::new(),
        }
    }

    /// a tool result that also carries the process exit code.
    #[must_use]
    pub const fn with_exit_code(mut self, exit_code: i32) -> Self {
        self.exit_code = Some(exit_code);
        self
    }

    /// a tool result that also carries the pictures the call produced.
    #[must_use]
    pub fn with_images(mut self, images: Vec<sa_proto::session::ImageAttachment>) -> Self {
        self.images = images;
        self
    }
}

/// executes tool calls. the registry is the daemon's; tests use [`EmptyTools`].
pub trait ToolExecutor: Send + Sync {
    /// the tool schemas advertised to the model.
    fn specs(&self) -> Vec<ToolSpec>;
    /// runs one call to completion.
    fn execute(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolOutcome, String>>;

    /// the same call, reporting output as it arrives.
    ///
    /// a tool that says nothing until it is finished is the default: only a tool that runs
    /// a process has anything to report before the end.
    fn execute_streaming<'a>(
        &'a self,
        call: ToolCall,
        _sink: &'a dyn OutputSink,
    ) -> BoxFuture<'a, Result<ToolOutcome, String>> {
        self.execute(call)
    }
}

/// where a tool's output goes while the tool is still running, so the operator sees a long
/// command working rather than a blank frame until it ends.
pub trait OutputSink: Send + Sync {
    /// a chunk of output as it arrives.
    fn output(&self, call_id: &str, chunk: &str);
    /// a tool that has something to record beyond its output, like the end of a goal. a
    /// sink that only carries text keeps the default and loses nothing.
    fn event(&self, _kind: &str, _payload: &Value) {}
}

/// a sink that keeps nothing, for a call nobody is watching live.
#[non_exhaustive]
pub struct NoOutput;

impl OutputSink for NoOutput {
    fn output(&self, _call_id: &str, _chunk: &str) {}
}

/// the sink a turn writes a tool's live output to: the session's event log, so a client
/// that attaches mid-command sees it too.
struct ToolStream<'a> {
    sink: &'a dyn EventSink,
    turn_id: &'a str,
}

impl OutputSink for ToolStream<'_> {
    fn event(&self, kind: &str, payload: &Value) {
        drop(self.sink.append(kind, payload));
    }

    fn output(&self, call_id: &str, chunk: &str) {
        // a dropped chunk costs a line of the live view, never the recorded output: the
        // tool's result is appended whole when it finishes.
        drop(self.sink.append(
            kinds::TOOL_DELTA,
            &json!({"turn_id": self.turn_id, "call_id": call_id, "text": chunk}),
        ));
    }
}

/// a tool set that has no tools; every call is refused as unknown.
#[non_exhaustive]
pub struct EmptyTools;

impl ToolExecutor for EmptyTools {
    fn specs(&self) -> Vec<ToolSpec> {
        Vec::new()
    }

    fn execute(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolOutcome, String>> {
        Box::pin(async move { Err(format!("unknown tool: {}", call.name)) })
    }
}

/// one turn's inputs, as the agent loop needs them.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TurnRequest {
    /// the turn's id, stamped on every event it writes.
    pub turn_id: String,
    /// the operator's prompt for this turn.
    pub prompt: String,
    /// the model to stream from.
    pub model: String,
    /// the session's workspace. the daemon serves many workspaces, so its own cwd is
    /// meaningless to a turn.
    pub workspace: String,
    /// the events before this turn, as replayed from the log.
    pub history: Vec<Event>,
    /// the summary a previous compaction left.
    pub compaction_summary: Option<String>,
    /// the project context the daemon found, as one section of the system prompt.
    pub context: Option<String>,
    /// the cap on output tokens, when the model has one.
    pub max_tokens: Option<u64>,
    /// the reasoning effort to ask for, when the model accepts one.
    pub reasoning_effort: Option<String>,
    /// whether the turn continues the final assistant message rather than starting a new one.
    pub continue_final: bool,
    /// pictures attached to the prompt.
    pub images: Vec<sa_proto::session::ImageAttachment>,
    /// where output too long for the context is kept whole, when the daemon names a place.
    pub spill_dir: Option<std::path::PathBuf>,
}

impl TurnRequest {
    /// a turn request carrying the four fields every turn has, with the rest unset.
    #[must_use]
    pub fn new(
        turn_id: impl Into<String>,
        prompt: impl Into<String>,
        model: impl Into<String>,
        workspace: impl Into<String>,
    ) -> Self {
        Self {
            turn_id: turn_id.into(),
            prompt: prompt.into(),
            model: model.into(),
            workspace: workspace.into(),
            history: Vec::new(),
            compaction_summary: None,
            context: None,
            max_tokens: None,
            reasoning_effort: None,
            continue_final: false,
            images: Vec::new(),
            spill_dir: None,
        }
    }
}

/// why a turn ended, and what it cost.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TurnOutcome {
    /// the last round-trip's stop reason.
    pub finish_reason: String,
    /// the turn's total billed tokens.
    pub usage: Usage,
    /// the final assistant text.
    pub text: String,
}

impl TurnOutcome {
    /// why a turn ended, the tokens it billed and what it said.
    #[must_use]
    pub fn new(finish_reason: impl Into<String>, usage: Usage, text: impl Into<String>) -> Self {
        Self {
            finish_reason: finish_reason.into(),
            usage,
            text: text.into(),
        }
    }
}

/// the turn loop: transcript, model stream, tool calls and the event log.
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: Arc<dyn ToolExecutor>,
    sink: Arc<dyn EventSink>,
}

/// per-turn bookkeeping shared by the hook and the outer cancellation path.
#[derive(Default)]
struct TurnState {
    /// text of the round-trip in flight, for the cancelled-turn record.
    text: String,
    /// the call announced but not yet answered.
    tool: Option<InFlight>,
    /// steering messages already folded into requests, so later round-trips keep them.
    steering: Vec<Steering>,
}

/// a steering message folded into the turn's requests.
struct Steering {
    /// what the operator sent.
    message: String,
    /// where the message sits in the committed conversation: the scheduled message
    /// position at which it was taken, counting any steering already folded before it.
    /// fixed here so later round-trips keep it in place rather than repeating it at the
    /// end, which made the model believe the operator kept saying the same thing.
    at: usize,
}

/// a tool call announced to the log and still running.
struct InFlight {
    call_id: String,
    started: std::time::Instant,
}

/// tool metadata the registry can carry across rig's dispatch boundary, because rig's
/// `ToolOutput` has no place for the exit code or truncation flag.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct ToolMeta {
    output: String,
    truncated: bool,
    exit_code: Option<i32>,
    images: Vec<sa_proto::session::ImageAttachment>,
    error: Option<String>,
}

impl ContextValue for ToolMeta {
    const KEY: &'static str = "sa_tool_meta";
}

impl Agent {
    /// an agent over a provider, a tool executor and an event sink.
    #[must_use]
    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<dyn ToolExecutor>,
        sink: Arc<dyn EventSink>,
    ) -> Self {
        Self {
            provider,
            tools,
            sink,
        }
    }

    /// runs `work`, giving up the moment the operator cancels.
    ///
    /// cancellation is a flag, so a plain await on a stalled provider would not observe it
    /// until the endpoint produced something. polling turns escape into a 25ms guarantee.
    async fn until_cancelled<F>(&self, work: F) -> Option<F::Output>
    where
        F: Future,
    {
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                output = &mut work => return Some(output),
                () = tokio::time::sleep(CANCEL_POLL) => {
                    if self.sink.is_cancelled() {
                        return None;
                    }
                }
            }
        }
    }

    /// runs one turn to completion: model calls, tool calls and events, until it ends.
    pub async fn run_turn(&self, request: TurnRequest) -> Result<TurnOutcome, AgentError> {
        let (system, mut messages) = self.build_transcript(&request)?;
        let Some(prompt) = messages.pop() else {
            return Err(AgentError::Llm(crate::llm::LlmError::Stream(
                "a turn needs at least one message".to_owned(),
            )));
        };

        let state = Arc::new(Mutex::new(TurnState::default()));
        let hook = TurnHook {
            sink: Arc::clone(&self.sink),
            turn_id: request.turn_id.clone(),
            state: Arc::clone(&state),
            continue_final: request.continue_final,
            reasoning_effort: request.reasoning_effort.clone(),
            tools: Arc::clone(&self.tools),
            spill_dir: request.spill_dir.clone(),
        };

        let model = self
            .provider
            .model(&request.model)
            .map_err(AgentError::Llm)?;
        let mut builder = AgentBuilder::new(model)
            .preamble(system.text())
            .add_hook(hook);
        for spec in self.tools.specs() {
            if let Some(tool) = dynamic_tool(
                &spec,
                Arc::clone(&self.tools),
                Arc::clone(&self.sink),
                request.turn_id.clone(),
                Arc::clone(&state),
                request.spill_dir.clone(),
            ) {
                builder = builder.dynamic_tool(tool);
            }
        }
        let agent = builder.build();
        // no iteration cap: a long job is never cut short.
        let mut runner = agent
            .prompt(prompt)
            .history(messages)
            .max_turns(usize::MAX >> 1);
        if let Some(max_tokens) = request.max_tokens {
            runner = runner.max_tokens(max_tokens);
        }

        let run = async {
            use futures_util::StreamExt as _;
            let mut events = runner.stream();
            let mut response = None;
            while let Some(item) = events.next().await {
                match item {
                    Ok(rig_agent::agent::MultiTurnStreamItem::FinalResponse(done)) => {
                        response = Some(done);
                    }
                    Ok(_) => {}
                    Err(error) => return Err(error),
                }
            }
            response.ok_or_else(|| {
                rig_agent::completion::PromptError::Provider(
                    rig_core::error::ProviderError::Response(
                        "agent run ended without producing a final response".to_owned(),
                    ),
                )
            })
        };
        let Some(result) = self.until_cancelled(run).await else {
            close_cancelled(&self.sink, &request.turn_id, &state);
            return Err(AgentError::Cancelled);
        };
        match result {
            Ok(response) => Ok(outcome_of(&response)),
            Err(rig_agent::completion::PromptError::Cancelled { .. }) => {
                close_cancelled(&self.sink, &request.turn_id, &state);
                Err(AgentError::Cancelled)
            }
            Err(error) => {
                close_cancelled(&self.sink, &request.turn_id, &state);
                Err(AgentError::Llm(crate::llm::LlmError::Stream(
                    error.to_string(),
                )))
            }
        }
    }

    fn build_transcript(
        &self,
        request: &TurnRequest,
    ) -> Result<(SystemPrompt, Vec<rig_core::completion::Message>), AgentError> {
        let mut system = system_prompt(&self.tools.specs(), &request.workspace);
        if let Some(context) = &request.context {
            system
                .sections
                .push(Section::new("project_context", context.clone()));
        }
        let mut messages = Vec::new();

        // the summary a compaction left stands in place of the turns it folded, as its own
        // entry ahead of what survived, the way rig-memory's apply_summary splices it in.
        if let Some(summary) = &request.compaction_summary {
            messages.push(message::user(summary.clone()));
        }

        messages.extend(
            messages_from_events(&request.history, Some(request.turn_id.as_str()))?
                .into_iter()
                .map(|built| built.message),
        );

        // a continued answer ends the conversation: a prompt would start a new one instead
        // of carrying on the message that was interrupted.
        if !request.continue_final {
            messages.push(if request.images.is_empty() {
                message::user(request.prompt.clone())
            } else {
                message::user_with_images(request.prompt.clone(), &request.images)
            });
        }
        Ok((system, messages))
    }
}

/// the hook that writes the daemon's events as rig-agent's engine drives the turn.
struct TurnHook {
    sink: Arc<dyn EventSink>,
    turn_id: String,
    state: Arc<Mutex<TurnState>>,
    continue_final: bool,
    reasoning_effort: Option<String>,
    tools: Arc<dyn ToolExecutor>,
    spill_dir: Option<std::path::PathBuf>,
}

impl TurnHook {
    fn emit(&self, kind: &str, payload: &Value) {
        drop(self.sink.append(kind, payload));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TurnState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl AgentHook for TurnHook {
    async fn on_completion_call(
        &self,
        _ctx: &HookContext,
        event: CompletionCallEvent<'_>,
    ) -> CompletionCallAction {
        std::future::ready(()).await;
        // one steering message per round-trip: a queue of redirects is not a single
        // confused prompt. the message lands after the prompt this round-trip answers,
        // and the next round-trip for the same turn keeps it at that position rather
        // than appending it again: the model read each repeat as the operator saying
        // the same thing once more.
        // rig always puts the prompt last, so a steer taken before the opening model
        // call cannot sit after it: leaving it queued delivers it after the next round's
        // prompt, or as the next turn's prompt when this one has no further round.
        if event.turn > 1 {
            if let Some(message) = self.sink.take_steering() {
                let mut state = self.lock();
                let at = event
                    .history
                    .len()
                    .saturating_add(1)
                    .saturating_add(state.steering.len());
                state.steering.push(Steering { message, at });
            }
        }
        let mut patch = RequestPatch::new();
        {
            let state = self.lock();
            if !state.steering.is_empty() {
                let mut history: Vec<Arc<rig_core::completion::Message>> = event.history.to_vec();
                for steering in &state.steering {
                    let at = steering.at.min(history.len());
                    history.insert(at, Arc::new(message::user(steering.message.clone())));
                }
                patch = patch.history(history);
            }
        }
        let mut params = serde_json::Map::new();
        if let Some(effort) = &self.reasoning_effort {
            let value = crate::llm::effort_score(effort)
                .map_or_else(|| Value::String(effort.clone()), Value::from);
            params.insert("reasoning_effort".to_owned(), value);
        }
        if self.continue_final && event.turn == 1 {
            params.insert("continue_final_message".to_owned(), Value::Bool(true));
        }
        if !params.is_empty() {
            patch = patch.additional_params(Value::Object(params));
        }
        if patch.is_empty() {
            CompletionCallAction::Continue
        } else {
            CompletionCallAction::Patch(patch)
        }
    }

    async fn on_text_delta(&self, _ctx: &HookContext, event: TextDelta<'_>) -> ObservationAction {
        std::future::ready(()).await;
        self.lock().text.push_str(event.delta);
        self.emit(
            kinds::LLM_DELTA,
            &json!({"turn_id": self.turn_id, "text": event.delta}),
        );
        ObservationAction::Continue
    }

    async fn on_reasoning_delta(
        &self,
        _ctx: &HookContext,
        event: ReasoningDelta<'_>,
    ) -> ObservationAction {
        std::future::ready(()).await;
        self.emit(
            kinds::LLM_REASONING,
            &json!({"turn_id": self.turn_id, "text": event.delta}),
        );
        ObservationAction::Continue
    }

    async fn on_model_turn_finished(
        &self,
        _ctx: &HookContext,
        event: ModelTurnFinished<'_>,
    ) -> ModelTurnAction {
        std::future::ready(()).await;
        let text: String = event
            .content
            .iter()
            .filter_map(|content| match content {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect();
        let has_calls = event
            .content
            .iter()
            .any(|content| matches!(content, AssistantContent::ToolCall(_)));
        let stop_reason = if has_calls {
            "tool_calls".to_owned()
        } else {
            finish_reason_string(event.finish_reason).to_owned()
        };
        let prompt_tokens = event.usage.input_tokens.unwrap_or(0);
        let completion_tokens = event.usage.output_tokens.unwrap_or(0);
        let cached_tokens = event.usage.cached_input_tokens.unwrap_or(0);
        if prompt_tokens > 0 {
            self.emit(
                kinds::TURN_CONTEXT,
                &json!({"turn_id": self.turn_id, "tokens": prompt_tokens}),
            );
        }
        self.emit(
            kinds::LLM_COMPLETED,
            &json!({
                "turn_id": self.turn_id,
                "stop_reason": stop_reason,
                "text": text,
                "purpose": "turn",
                "usage": {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "cached_tokens": cached_tokens,
                },
            }),
        );
        self.lock().text.clear();
        ModelTurnAction::Continue
    }

    /// a call to a tool the turn did not advertise still runs through the executor, so it
    /// is answered with what the executor says (such as an unknown-tool correction) instead
    /// of failing the whole run.
    async fn on_invalid_tool_call(
        &self,
        _ctx: &HookContext,
        event: &InvalidToolCallContext,
    ) -> Option<InvalidToolCallAction> {
        if !matches!(event.reason, InvalidToolCallReason::UnknownTool) {
            return None;
        }
        let call_id = event
            .tool_call_id
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        let arguments = event.args.clone().unwrap_or_else(|| "{}".to_owned());
        let args = serde_json::from_str(&arguments).unwrap_or(Value::Null);
        self.emit(
            kinds::TOOL_REQUESTED,
            &json!({
                "turn_id": self.turn_id,
                "call_id": call_id,
                "tool": event.tool_name,
                "args": args,
            }),
        );
        self.lock().tool = Some(InFlight {
            call_id: call_id.clone(),
            started: crate::clock::now(),
        });
        let call = ToolCall {
            id: call_id.clone(),
            name: event.tool_name.clone(),
            arguments,
        };
        let stream = ToolStream {
            sink: &*self.sink,
            turn_id: &self.turn_id,
        };
        let started = self.lock().tool.take().map(|inflight| inflight.started);
        let duration_ms = started.map_or(0, |started| {
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
        });
        match self.tools.execute_streaming(call, &stream).await {
            Ok(outcome) => {
                let spill = self
                    .spill_dir
                    .as_ref()
                    .map(|dir| rig_tools::Spill(dir.clone()));
                let (output, truncated) =
                    cap_tool_output(outcome.output, spill.as_ref(), &event.tool_name);
                let mut payload = json!({
                    "turn_id": self.turn_id,
                    "call_id": call_id,
                    "output": output,
                    "truncated": truncated,
                    "exit_code": outcome.exit_code,
                    "duration_ms": duration_ms,
                });
                if !outcome.images.is_empty() {
                    if let Some(object) = payload.as_object_mut() {
                        object.insert("images".to_owned(), json!(outcome.images));
                    }
                }
                self.emit(kinds::TOOL_COMPLETED, &payload);
                Some(InvalidToolCallAction::skip(output))
            }
            Err(error) => {
                self.emit(
                    kinds::TOOL_FAILED,
                    &json!({
                        "turn_id": self.turn_id,
                        "call_id": call_id,
                        "error": error,
                        "class": "tool_error",
                    }),
                );
                Some(InvalidToolCallAction::skip(format!("error: {error}")))
            }
        }
    }

    async fn on_dispatch(&self, _ctx: &HookContext, event: DispatchEvent<'_>) -> DispatchAction {
        std::future::ready(()).await;
        if let Some(tool) = event.tool_name() {
            let call_id = event.call_id.map(ToString::to_string).unwrap_or_default();
            let args = event.tool_args().map_or(Value::Null, |raw| {
                serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()))
            });
            self.emit(
                kinds::TOOL_REQUESTED,
                &json!({
                    "turn_id": self.turn_id,
                    "call_id": call_id,
                    "tool": tool,
                    "args": args,
                }),
            );
            self.lock().tool = Some(InFlight {
                call_id,
                started: crate::clock::now(),
            });
        }
        DispatchAction::Proceed
    }

    async fn on_outcome(&self, _ctx: &HookContext, event: OutcomeEvent<'_>) -> OutcomeAction {
        std::future::ready(()).await;
        if event.tool_name().is_some() {
            let call_id = event.call_id.map(ToString::to_string).unwrap_or_default();
            let duration_ms = self
                .lock()
                .tool
                .take()
                .filter(|inflight| inflight.call_id == call_id)
                .map_or(0, |inflight| {
                    u64::try_from(inflight.started.elapsed().as_millis()).unwrap_or(u64::MAX)
                });
            let meta = event
                .tool_context()
                .and_then(|context| context.result::<ToolMeta>().ok().flatten());
            let failed = event
                .tool_result()
                .is_some_and(|result| !result.is_success())
                || meta.as_ref().is_some_and(|meta| meta.error.is_some());
            if failed {
                let error = meta
                    .as_ref()
                    .and_then(|meta| meta.error.clone())
                    .or_else(|| {
                        event.tool_result().and_then(|result| {
                            result.error().map(|error| error.message().to_owned())
                        })
                    })
                    .unwrap_or_else(|| "tool failed".to_owned());
                self.emit(
                    kinds::TOOL_FAILED,
                    &json!({
                        "turn_id": self.turn_id,
                        "call_id": call_id,
                        "error": error,
                        "class": "tool_error",
                    }),
                );
            } else {
                let meta = meta.unwrap_or_default();
                let mut payload = json!({
                    "turn_id": self.turn_id,
                    "call_id": call_id,
                    "output": meta.output,
                    "truncated": meta.truncated,
                    "exit_code": meta.exit_code,
                    "duration_ms": duration_ms,
                });
                if !meta.images.is_empty() {
                    if let Some(object) = payload.as_object_mut() {
                        object.insert("images".to_owned(), json!(meta.images));
                    }
                }
                self.emit(kinds::TOOL_COMPLETED, &payload);
            }
        }
        OutcomeAction::Proceed
    }
}

/// closes what a cancelled or failed turn left open: an announced tool call gets its
/// terminal event, and partial text is recorded as a cancelled answer so the next turn has
/// something to carry on from.
fn close_cancelled(sink: &Arc<dyn EventSink>, turn_id: &str, state: &Arc<Mutex<TurnState>>) {
    let mut state = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !state.text.is_empty() {
        let text = std::mem::take(&mut state.text);
        drop(sink.append(
            kinds::LLM_COMPLETED,
            &json!({
                "turn_id": turn_id,
                "stop_reason": "cancelled",
                "text": text,
                "purpose": "turn",
                "usage": {
                    "prompt_tokens": 0,
                    "completion_tokens": 0,
                    "cached_tokens": 0,
                },
            }),
        ));
    }
    if let Some(inflight) = state.tool.take() {
        drop(sink.append(
            kinds::TOOL_FAILED,
            &json!({
                "turn_id": turn_id,
                "call_id": inflight.call_id,
                "error": "cancelled before the tool finished",
                "class": "interrupted",
            }),
        ));
    }
}

/// wraps one tool of the registry as a rig dynamic tool, so rig-agent dispatches it.
fn dynamic_tool(
    spec: &ToolSpec,
    tools: Arc<dyn ToolExecutor>,
    sink: Arc<dyn EventSink>,
    turn_id: String,
    state: Arc<Mutex<TurnState>>,
    spill_dir: Option<std::path::PathBuf>,
) -> Option<DynamicTool> {
    let name = rig_core::completion::message::ToolName::new(&spec.name).ok()?;
    let tool_name = spec.name.clone();
    Some(DynamicTool::new_with_context(
        name,
        spec.description.clone(),
        spec.parameters.clone(),
        move |context: &mut ToolContext, args: Value| {
            let tools = Arc::clone(&tools);
            let sink = Arc::clone(&sink);
            let turn_id = turn_id.clone();
            let state = Arc::clone(&state);
            let tool_name = tool_name.clone();
            let spill_dir = spill_dir.clone();
            Box::pin(async move {
                execute_dynamic_tool(
                    &*tools,
                    &*sink,
                    &turn_id,
                    &state,
                    &tool_name,
                    spill_dir.as_ref(),
                    context,
                    args,
                )
                .await
            })
        },
    ))
}

/// runs one tool call and shapes its result as rig's output, carrying the extra metadata
/// (exit code, truncation, images, raw error) in the published tool context.
#[expect(
    clippy::too_many_arguments,
    reason = "the tool-call seam carries the turn context explicitly instead of a struct"
)]
async fn execute_dynamic_tool(
    tools: &dyn ToolExecutor,
    sink: &dyn EventSink,
    turn_id: &str,
    state: &Mutex<TurnState>,
    name: &str,
    spill_dir: Option<&std::path::PathBuf>,
    context: &mut ToolContext,
    args: Value,
) -> Result<ToolOutput, ToolExecutionError> {
    let call_id = state
        .lock()
        .ok()
        .and_then(|state| state.tool.as_ref().map(|inflight| inflight.call_id.clone()))
        .unwrap_or_default();
    let call = ToolCall {
        id: call_id,
        name: name.to_owned(),
        arguments: args.to_string(),
    };
    let stream = ToolStream { sink, turn_id };
    match tools.execute_streaming(call, &stream).await {
        Ok(outcome) => {
            let spill = spill_dir.map(|dir| rig_tools::Spill(dir.clone()));
            let (output, truncated) = cap_tool_output(outcome.output, spill.as_ref(), name);
            let mut parts = vec![ToolResultContent::text(output.clone())];
            for image in &outcome.images {
                let media_type: Option<ImageMediaType> =
                    rig_core::completion::message::MimeType::from_mime_type(&image.media_type);
                parts.push(ToolResultContent::image_base64(
                    image.data.clone(),
                    media_type,
                    None,
                ));
            }
            let meta = ToolMeta {
                output,
                truncated,
                exit_code: outcome.exit_code,
                images: outcome.images,
                error: None,
            };
            context
                .insert_result(meta)
                .map_err(|error| ToolExecutionError::other(error.to_string()))?;
            ToolOutput::content(parts).map_err(|error| ToolExecutionError::other(error.to_string()))
        }
        Err(error) => {
            let meta = ToolMeta {
                error: Some(error.clone()),
                ..ToolMeta::default()
            };
            context
                .insert_result(meta)
                .map_err(|err| ToolExecutionError::other(err.to_string()))?;
            Err(ToolExecutionError::other(format!("error: {error}")))
        }
    }
}

/// the outcome of a finished run, as the daemon records it.
fn outcome_of(response: &rig_agent::agent::PromptResponse) -> TurnOutcome {
    let last = response.completion_calls.last();
    let finish_reason = last
        .and_then(|call| call.finish_reason.as_ref())
        .map_or("stop", |reason| finish_reason_string(Some(reason)))
        .to_owned();
    let usage = Usage::new(
        response.usage.input_tokens.unwrap_or(0),
        response.usage.output_tokens.unwrap_or(0),
        response.usage.cached_input_tokens.unwrap_or(0),
        None,
    );
    TurnOutcome {
        finish_reason,
        usage,
        text: response.output(),
    }
}

/// rig's finish reason as the log spells it.
#[expect(
    clippy::missing_const_for_fn,
    reason = "kept a plain fn so the match stays readable; const buys nothing here"
)]
fn finish_reason_string(reason: Option<&rig_core::completion::FinishReason>) -> &str {
    use rig_core::completion::FinishReason;
    match reason {
        Some(FinishReason::Length) => "length",
        Some(FinishReason::ToolCalls) => "tool_calls",
        Some(FinishReason::ContentFilter) => "content_filter",
        Some(FinishReason::Other(other)) => other.as_str(),
        _ => "stop",
    }
}

/// who the agent is, what it can do, and how to behave. the tool list is generated from
/// the registry so the prompt cannot drift from the tools that are actually callable.
fn system_prompt(tools: &[ToolSpec], workspace: &str) -> SystemPrompt {
    let mut tools_text = String::new();
    for tool in tools {
        writeln!(tools_text, "- {}: {}", tool.name, tool.description).unwrap_or(());
    }

    let sections = vec![
        Section::new("tools", tools_text),
        Section::new(
            "rules",
            // shell is the fallback, not the default: every built-in tool is bounded,
            // structured and needs no external program, which is what makes the agent
            // work on a machine that has none of them.
            "- prefer the built-in tools: read a file before editing it, search with \
             `search`, list files with `list`, and change code with `edit` rather than \
             rewriting the file\n\
             - you can see images: `read` returns a `png`, `jpeg`, `gif` or `webp` file as \
             the picture itself, so read a screenshot, a diagram or a photo to look at it \
             rather than asking what it shows. an image the operator names in a prompt is \
             already attached to that prompt, so look at it there\n\
             - use `shell` for what no built-in tool does: running the project's tests, \
             builds and its own commands\n\
             - use lsp references and lsp rename rather than a text search when a \
             symbol is renamed, so every use changes and nothing else does\n\
             - run the project's own checks after changing code\n\
             - keep replies short",
        ),
    ];

    SystemPrompt {
        role: format!(
            "You are stuffies-agent, a coding agent working in the workspace at {workspace}. \
             Tool paths resolve inside it; a path outside it is an error."
        ),
        sections,
    }
}

/// one message the transcript builds from the event log, and the seq of the first event
/// needed to rebuild it.
///
/// `start_seq` is the boundary a compaction folds up to: keeping this message means folding
/// only events before its start. a round of tool calls starts at the `llm.completed` that
/// named the calls, not at the first result, because the calls are what the assistant
/// message carries.
pub(crate) struct Built {
    pub message: rig_core::completion::Message,
    pub start_seq: u64,
}

/// one tool result inside a round, held until the round ends so the assistant message can
/// carry every call the model made before the first result is emitted.
struct RoundResult {
    /// the seq of the completed or failed event.
    seq: u64,
    /// the call this answers.
    call_id: String,
    /// what the tool said, or the error text.
    content: String,
    /// pictures the tool produced.
    images: Vec<sa_proto::session::ImageAttachment>,
}

/// emits one round's assistant tool-call message followed by its results in call order.
///
/// a model can request several tools in one answer, and rig dispatches them one after
/// another, so each call's result event can arrive before the next call is announced.
/// emitting the assistant message at the first result then dropped the later calls from
/// the next turn's transcript; buffering the round until it ends keeps every call and its
/// result paired.
fn flush_round(
    out: &mut Vec<Built>,
    asked: &[ToolCall],
    asked_text: &str,
    round_start: u64,
    results: &mut Vec<RoundResult>,
) -> Result<(), crate::llm::LlmError> {
    let mut remaining = std::mem::take(results);
    if asked.is_empty() {
        return Ok(());
    }
    let first_result_seq = remaining.first().map_or(round_start, |result| result.seq);
    let start_seq = if round_start > 0 {
        round_start
    } else {
        first_result_seq
    };
    out.push(Built {
        message: message::assistant_with_calls(asked_text, asked)?,
        start_seq,
    });
    for call in asked {
        if let Some(index) = remaining
            .iter()
            .position(|result| result.call_id == call.id)
        {
            let result = remaining.remove(index);
            out.push(Built {
                message: message::tool_result(call, result.content, &result.images)?,
                start_seq: result.seq,
            });
        }
    }
    Ok(())
}

/// the conversation the event log holds: prompts, steering, assistant text, tool calls and
/// their results, in order. `own_turn` skips the `turn.started` whose prompt is supplied as
/// the request's last message rather than replayed from the log.
pub(crate) fn messages_from_events(
    events: &[Event],
    own_turn: Option<&str>,
) -> Result<Vec<Built>, crate::llm::LlmError> {
    let mut out = Vec::new();
    // one round of calls at a time: each round announces its own calls before their
    // results, because a result whose call was never announced is an orphan, and rig
    // drops it on the way to the wire.
    let mut asked: Vec<ToolCall> = Vec::new();
    let mut asked_text = String::new();
    let mut round_start: u64 = 0;
    let mut results: Vec<RoundResult> = Vec::new();
    for event in events {
        match event.kind.as_str() {
            kinds::TURN_STARTED => {
                flush_round(&mut out, &asked, &asked_text, round_start, &mut results)?;
                asked.clear();
                asked_text.clear();
                round_start = 0;
                if let Some(prompt) = event.payload.get("prompt").and_then(Value::as_str) {
                    let own = own_turn.is_some_and(|turn| {
                        event.payload.get("turn_id").and_then(Value::as_str) == Some(turn)
                    });
                    if !own {
                        let images: Vec<sa_proto::session::ImageAttachment> =
                            event.payload.get("images").map_or_else(Vec::new, |value| {
                                serde_json::from_value(value.clone()).unwrap_or_default()
                            });
                        let built = if images.is_empty() {
                            message::user(prompt)
                        } else {
                            message::user_with_images(prompt, &images)
                        };
                        out.push(Built {
                            message: built,
                            start_seq: event.seq,
                        });
                    }
                }
            }
            kinds::TURN_STEERED => {
                flush_round(&mut out, &asked, &asked_text, round_start, &mut results)?;
                asked.clear();
                asked_text.clear();
                round_start = 0;
                if let Some(prompt) = event.payload.get("prompt").and_then(Value::as_str) {
                    out.push(Built {
                        message: message::user(prompt),
                        start_seq: event.seq,
                    });
                }
            }
            kinds::LLM_COMPLETED => {
                flush_round(&mut out, &asked, &asked_text, round_start, &mut results)?;
                asked.clear();
                asked_text.clear();
                round_start = 0;
                let text = event.payload.get("text").and_then(Value::as_str);
                let calls_tools =
                    event.payload.get("stop_reason").and_then(Value::as_str) == Some("tool_calls");
                if calls_tools {
                    // a new round: the calls that follow are its own, and its assistant
                    // message is emitted once the round ends, with every call it made.
                    asked_text = text.unwrap_or_default().to_owned();
                    round_start = event.seq;
                } else if let Some(text) = text {
                    if !text.is_empty() {
                        out.push(Built {
                            message: message::assistant(text),
                            start_seq: event.seq,
                        });
                    }
                }
            }
            kinds::TOOL_REQUESTED => {
                let id = event
                    .payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let name = event
                    .payload
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if id.is_empty() || name.is_empty() {
                    continue;
                }
                asked.push(ToolCall {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    arguments: event
                        .payload
                        .get("args")
                        .cloned()
                        .unwrap_or(Value::Null)
                        .to_string(),
                });
            }
            kinds::TOOL_COMPLETED | kinds::TOOL_FAILED => {
                let call_id = event
                    .payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if call_id.is_empty() {
                    continue;
                }
                let content = event
                    .payload
                    .get("output")
                    .and_then(Value::as_str)
                    .map_or_else(
                        || {
                            format!(
                                "error: {}",
                                event
                                    .payload
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("failed")
                            )
                        },
                        str::to_owned,
                    );
                let images: Vec<sa_proto::session::ImageAttachment> =
                    event.payload.get("images").map_or_else(Vec::new, |value| {
                        serde_json::from_value(value.clone()).unwrap_or_default()
                    });
                results.push(RoundResult {
                    seq: event.seq,
                    call_id: call_id.to_owned(),
                    content,
                    images,
                });
            }
            _ => {}
        }
    }
    flush_round(&mut out, &asked, &asked_text, round_start, &mut results)?;
    Ok(out)
}

/// bounds a tool result so one flooding command cannot eat the context, keeping the end of a
/// long output with rig-tools' line budget and, when a spill directory is configured, the
/// whole output in a file the model can read. the event records whether anything was cut.
pub(crate) fn cap_tool_output(
    output: String,
    spill: Option<&rig_tools::Spill>,
    tool: &str,
) -> (String, bool) {
    let limit = rig_tools::OutputLimit::default();
    let (kept, dropped) = limit.tail(&output);
    if dropped == 0 && kept.len() == output.len() {
        return (output, false);
    }
    let mut capped = String::new();
    let mut spilled = false;
    if let Some(spill) = spill {
        use std::io::Write as _;
        if let Ok((path, mut file)) = spill.create(tool) {
            if file.write_all(output.as_bytes()).is_ok() {
                writeln!(
                    capped,
                    "[{dropped} earlier lines dropped; full output at {}]",
                    path.display()
                )
                .unwrap_or(());
                spilled = true;
            }
        }
    }
    if !spilled {
        writeln!(capped, "[{dropped} earlier lines dropped]").unwrap_or(());
    }
    capped.push_str(kept);
    (capped, true)
}
