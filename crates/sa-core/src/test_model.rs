//! a scripted rig completion model for tests.
//!
//! the wire, decoder and frames are rig's own test doubles
//! ([`rig_core::test_utils::MockScript`], `MockDecoder`, `MockFrame`); this adds only a
//! pushable script, recording of the requests seen, and a receiver-backed stream for tests
//! that hold a turn open or gate it.
#![expect(
    clippy::result_large_err,
    reason = "the scripted model mirrors the provider trait error type"
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use rig_core::completion::{CompletionRequest, FinishReason, Usage};
use rig_core::driver::{DynModel, Exchange, Model, Opened, Opening, Transport};
use rig_core::error::{EncodeError, ProviderError};
use rig_core::operation::Completion;
use rig_core::test_utils::{
    MockDecoder, MockDocument, MockFrame, MockScript, MockStreamEvent, MOCK_API, MOCK_PROVIDER,
};
use rig_core::wire::{Descriptor, Mode, Wire};

use crate::llm::{DiscoveredEfforts, EffortsFuture, ModelInfo, ModelsFuture, Provider};

/// one frame of a scripted model stream.
pub type ScriptEvent = MockStreamEvent;

/// a chunk of assistant text.
#[must_use]
pub fn text(text: impl Into<String>) -> ScriptEvent {
    MockStreamEvent::text(text)
}

/// a chunk of reasoning text.
#[must_use]
pub fn reasoning(text: impl Into<String>) -> ScriptEvent {
    MockStreamEvent::reasoning_delta(text)
}

/// one complete tool call, its arguments as json text.
#[must_use]
pub fn tool_call(
    id: impl Into<String>,
    name: impl Into<String>,
    arguments: impl Into<String>,
) -> ScriptEvent {
    let arguments =
        serde_json::from_str(&arguments.into()).unwrap_or_else(|_| serde_json::json!({}));
    MockStreamEvent::tool_call(id, name, arguments)
}

/// the end of a stream, with its stop reason and token counts.
#[must_use]
pub fn done(
    stop_reason: impl Into<String>,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
) -> ScriptEvent {
    let usage = Usage::new()
        .input_tokens(prompt_tokens)
        .output_tokens(completion_tokens)
        .cached_input_tokens(cached_tokens);
    MockStreamEvent::FinalResponse(rig_core::operation::Finish {
        usage,
        reason: Some(finish_reason(&stop_reason.into())),
        ..rig_core::operation::Finish::default()
    })
}

/// a stream that failed after it started.
#[must_use]
pub fn failed(reason: impl Into<String>) -> ScriptEvent {
    MockStreamEvent::error(reason)
}

/// rig's finish reason for a scripted stop reason.
fn finish_reason(stop: &str) -> FinishReason {
    match stop {
        "stop" | "end_turn" => FinishReason::Stop,
        "length" | "max_tokens" => FinishReason::Length,
        "tool_calls" | "tool_use" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        other => FinishReason::Other(other.to_owned()),
    }
}

/// shared script state: the turns not yet consumed and the requests the model saw.
struct State {
    script: Mutex<VecDeque<Vec<ScriptEvent>>>,
    seen: Mutex<Vec<CompletionRequest>>,
}

/// a provider that replays a fixed script, one stream per call, recording each request.
pub struct ScriptedProvider {
    state: Arc<State>,
    models: Vec<ModelInfo>,
}

impl ScriptedProvider {
    /// a provider that replays `script`, one stream per call.
    #[must_use]
    pub fn new(script: Vec<Vec<ScriptEvent>>) -> Self {
        Self {
            state: Arc::new(State {
                script: Mutex::new(script.into_iter().collect()),
                seen: Mutex::new(Vec::new()),
            }),
            models: Vec::new(),
        }
    }

    /// adds a stream to the script.
    pub fn push(&self, stream: Vec<ScriptEvent>) {
        if let Ok(mut script) = self.state.script.lock() {
            script.push_back(stream);
        }
    }

    /// advertises the given model ids, as a real endpoint would.
    #[must_use]
    pub fn with_models(mut self, models: Vec<String>) -> Self {
        self.models = models
            .into_iter()
            .map(|id| ModelInfo {
                id,
                context_limit: None,
                effort_levels: Vec::new(),
                default_effort: None,
            })
            .collect();
        self
    }

    /// advertises a model with a context window.
    #[must_use]
    pub fn with_context(mut self, id: &str, context_limit: u64) -> Self {
        self.models = vec![ModelInfo {
            id: id.to_owned(),
            context_limit: Some(context_limit),
            effort_levels: Vec::new(),
            default_effort: None,
        }];
        self
    }

    /// advertises a model that accepts these effort values.
    #[must_use]
    pub fn with_efforts(mut self, id: &str, levels: &[&str]) -> Self {
        self.models = vec![ModelInfo {
            id: id.to_owned(),
            context_limit: None,
            effort_levels: levels.iter().map(|level| (*level).to_owned()).collect(),
            default_effort: None,
        }];
        self
    }

    /// every request the model has seen, in order.
    #[must_use]
    pub fn seen_requests(&self) -> Vec<CompletionRequest> {
        self.state
            .seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

impl Provider for ScriptedProvider {
    fn model(&self, id: &str) -> DynModel<Completion> {
        Model::new(
            test_wire(id),
            TestTransport {
                state: Arc::clone(&self.state),
            },
        )
        .erase()
    }

    fn list_models(&self) -> ModelsFuture<'_> {
        let models = self.models.clone();
        Box::pin(async move { Ok(models) })
    }

    fn probe_efforts<'a>(&'a self, _model: &'a str) -> EffortsFuture<'a> {
        Box::pin(async { DiscoveredEfforts::default() })
    }
}

/// a model whose stream is the receiver, so a test can hold it open, gate it, or end it.
#[must_use]
pub fn model_from_receiver(
    model: &str,
    rx: tokio::sync::mpsc::Receiver<ScriptEvent>,
) -> DynModel<Completion> {
    Model::new(
        test_wire(model),
        ReceiverTransport {
            rx: Arc::new(Mutex::new(Some(rx))),
        },
    )
    .erase()
}

/// rig's mock wire with this crate's replay target overrides: a fixed model id and tool
/// history kept even when no tools are advertised.
#[derive(Clone)]
struct TestWire {
    script: MockScript,
    id: String,
}

fn test_wire(id: &str) -> TestWire {
    TestWire {
        script: MockScript::default().with_id(id),
        id: id.to_owned(),
    }
}

impl std::fmt::Debug for TestWire {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TestWire")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl rig_core::completion::ReplayTarget for TestWire {
    fn api(&self) -> rig_core::completion::message::Api {
        MOCK_API
    }

    fn provider(&self) -> &'static str {
        MOCK_PROVIDER
    }

    fn model(&self) -> &str {
        &self.id
    }

    fn accepts(&self, _model: &str) -> rig_core::completion::history::Accepts {
        rig_core::completion::history::Accepts::ALL
    }

    fn map_options(
        &self,
        request: &CompletionRequest,
        fields: rig_core::completion::options::OptionFields<'_>,
    ) -> rig_core::completion::options::OptionMap {
        rig_core::completion::ReplayTarget::map_options(&self.script, request, fields)
    }

    /// tool calls and their results stay as tool history even when the request advertises
    /// no tools, so a refusal through the executor is answered as a tool result.
    fn declares_tools(&self, _request: &CompletionRequest) -> bool {
        true
    }
}

impl Wire for TestWire {
    type Op = Completion;
    type Payload = CompletionRequest;
    type Frame = MockFrame;
    type Event = MockFrame;
    type Decoder<'id> = MockDecoder<'id>;
    type Reassembler = MockDocument;

    fn describe(&self) -> Descriptor<'_> {
        Descriptor::new(MOCK_PROVIDER)
            .model(Some(self.id.as_str()))
            .replay(self)
    }

    fn encode(
        &self,
        request: CompletionRequest,
        mode: Mode,
    ) -> Result<CompletionRequest, EncodeError> {
        MockScript::encode(&self.script, request, mode)
    }

    fn decoder<'id>(&self) -> MockDecoder<'id> {
        MockDecoder::default()
    }
}

#[derive(Clone)]
struct TestTransport {
    state: Arc<State>,
}

impl Transport<TestWire> for TestTransport {
    fn send(&self, payload: CompletionRequest, _exchange: Exchange) -> Opening<MockFrame> {
        let state = Arc::clone(&self.state);
        Opening::new(async move {
            if let Ok(mut seen) = state.seen.lock() {
                seen.push(payload);
            }
            let turn = state
                .script
                .lock()
                .ok()
                .and_then(|mut script| script.pop_front())
                .unwrap_or_default();
            let stream = futures_util::stream::iter(
                turn.into_iter().map(|event| Ok(MockFrame::Event(event))),
            );
            Ok(Opened::new(stream))
        })
    }
}

#[derive(Clone)]
struct ReceiverTransport {
    rx: Arc<Mutex<Option<tokio::sync::mpsc::Receiver<ScriptEvent>>>>,
}

impl Transport<TestWire> for ReceiverTransport {
    fn send(&self, _payload: CompletionRequest, _exchange: Exchange) -> Opening<MockFrame> {
        let rx = self.rx.lock().ok().and_then(|mut slot| slot.take());
        Opening::new(async move {
            let Some(rx) = rx else {
                return Ok(Opened::failed(ProviderError::Provider(
                    "the scripted stream was already taken".to_owned(),
                )));
            };
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                rx.recv()
                    .await
                    .map(|event| (Ok(MockFrame::Event(event)), rx))
            });
            Ok(Opened::new(stream))
        })
    }
}
