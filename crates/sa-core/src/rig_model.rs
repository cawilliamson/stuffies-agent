//! the bridge between our [`Provider`] trait and rig's completion driver.
//!
//! rig-agent drives a run through a [`rig_core::driver::Model`] — a wire that encodes a
//! request and decodes its reply, paired with a transport that carries the payload. this
//! module is that pair for a `sa` provider: the payload is our [`ChatRequest`], each frame
//! is one [`Delta`], and the decoder writes them into rig's completion blocks. so a turn
//! can run on rig-agent's engine while the endpoint stays whatever implements [`Provider`]
//! (the real openai-compatible client, or a scripted one in a test).

use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;

use rig_core::completion::message::{Api, ToolName};
use rig_core::completion::prompt::SystemPrompt;
use rig_core::completion::{CompletionRequest, FinishReason, ReplayTarget, Usage};
use rig_core::driver::{DynModel, Exchange, Model, Opened, Opening, Transport};
use rig_core::error::{EncodeError, ProviderError};
use rig_core::operation::{Block, CallFragment, Completion, Finish};
use rig_core::wire::document::{Reassemble, Serves};
use rig_core::wire::{Descriptor, Flow, Mode, Out, Wire, WireEvent};
use serde_json::Value;

use crate::llm::{ChatRequest, Delta, Provider, ToolSpec};

/// a `sa` provider as a rig completion model.
pub fn provider_model(provider: Arc<dyn Provider>, model: &str) -> DynModel<Completion> {
    Model::new(
        ProviderWire {
            model: model.to_owned(),
        },
        ProviderTransport { provider },
    )
    .erase()
}

/// the wire: encode a rig completion request as our [`ChatRequest`], decode our [`Delta`]
/// frames as rig completion blocks.
#[derive(Clone, Debug)]
pub struct ProviderWire {
    model: String,
}

impl ReplayTarget for ProviderWire {
    fn api(&self) -> Api {
        Api::from_static("openai.chat")
    }

    fn provider(&self) -> &'static str {
        "openai"
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn accepts(&self, _model: &str) -> rig_core::completion::history::Accepts {
        rig_core::completion::history::Accepts::ALL
    }

    /// tool calls and their results stay as tool history even when the request advertises
    /// no tools, so an executor's own refusal is answered rather than rewritten to prose.
    fn declares_tools(&self, _request: &CompletionRequest) -> bool {
        true
    }

    fn map_options(
        &self,
        _request: &CompletionRequest,
        fields: rig_core::completion::options::OptionFields<'_>,
    ) -> rig_core::completion::options::OptionMap {
        use rig_core::completion::options::{Mapping, OptionMap};
        const UNSET: &str = "the agent does not set this option";
        OptionMap {
            reasoning: Mapping::of(fields.reasoning, |_| Mapping::Send(serde_json::json!({}))),
            cache: Mapping::of(fields.cache, |_| Mapping::Omit(UNSET)),
            service_tier: Mapping::of(fields.service_tier, |_| Mapping::Omit(UNSET)),
            verbosity: Mapping::of(fields.verbosity, |_| Mapping::Omit(UNSET)),
            parallel_tool_calls: Mapping::of(fields.parallel_tool_calls, |_| Mapping::Omit(UNSET)),
            top_p: Mapping::of(fields.top_p, |_| Mapping::Omit(UNSET)),
            seed: Mapping::of(fields.seed, |_| Mapping::Omit(UNSET)),
            stop: Mapping::of_stop(fields.stop, |_| Mapping::Omit(UNSET)),
            cache_key: Mapping::of(fields.cache_key, |_| Mapping::Omit(UNSET)),
        }
    }
}

impl Wire for ProviderWire {
    type Op = Completion;
    type Payload = ChatRequest;
    type Frame = Delta;
    type Event = Delta;
    type Decoder<'id> = DeltaDecoder<'id>;
    type Reassembler = NullDocument;

    fn describe(&self) -> Descriptor<'_> {
        Descriptor::new("openai")
            .model(Some(self.model.as_str()))
            .replay(self)
    }

    fn encode(&self, request: CompletionRequest, _mode: Mode) -> Result<ChatRequest, EncodeError> {
        Ok(chat_request(self, &request))
    }

    fn decoder<'id>(&self) -> DeltaDecoder<'id> {
        DeltaDecoder::default()
    }
}

/// converts a rig-prepared request into the shape our provider speaks.
fn chat_request(wire: &ProviderWire, request: &CompletionRequest) -> ChatRequest {
    let mut messages: Vec<rig_core::completion::Message> = request
        .chat_history
        .iter()
        .map(|message| (**message).clone())
        .collect();
    // rig-agent sends the preamble as a leading system message; our providers take the
    // system prompt beside the messages, so it moves back.
    let system = match messages.first() {
        Some(rig_core::completion::Message::System { content }) => {
            let role = content.clone();
            messages.remove(0);
            Some(SystemPrompt {
                role,
                sections: Vec::new(),
            })
        }
        _ => None,
    };
    let tools = request
        .tools
        .iter()
        .map(|tool| ToolSpec {
            name: tool.name.to_string(),
            description: tool.description.clone(),
            parameters: tool.parameters.clone(),
        })
        .collect();
    let params = request.additional_params.as_ref();
    let reasoning_effort = params
        .and_then(|value| value.get("reasoning_effort"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let continue_final = params
        .and_then(|value| value.get("continue_final_message"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    ChatRequest {
        model: request.model.clone().unwrap_or_else(|| wire.model.clone()),
        system,
        messages,
        tools,
        max_tokens: request.max_tokens,
        reasoning_effort,
        continue_final,
    }
}

/// decodes our delta frames into rig's completion blocks.
#[derive(Default)]
pub struct DeltaDecoder<'id> {
    reasoning: Option<usize>,
    brand: PhantomData<fn(&'id ()) -> &'id ()>,
}

impl<'id> rig_core::wire::Decoder<'id, Completion, Delta> for DeltaDecoder<'id> {
    type Event = Delta;

    fn classify(&self, frame: Delta) -> WireEvent<Delta> {
        WireEvent::Known(frame)
    }

    fn decode(
        &mut self,
        frame: Delta,
        mut out: Out<'id, Completion>,
    ) -> Result<Flow, ProviderError> {
        match frame {
            Delta::Text(text) => {
                out.end_run()?;
                out.run(Block::Text, &text)?;
            }
            Delta::Reasoning(text) => {
                out.end_run()?;
                let index = if let Some(index) = self.reasoning {
                    index
                } else {
                    let index = out.fresh_index();
                    out.open(index, Block::Reasoning { redacted: false }, Value::Null)?;
                    self.reasoning = Some(index);
                    index
                };
                out.push(index, &text)?;
            }
            Delta::ToolCall(call) => {
                out.end_run()?;
                if let Some(index) = self.reasoning.take() {
                    out.finish(index)?;
                }
                let index = out.fresh_index();
                out.fragment(
                    Some(index),
                    CallFragment {
                        id: Some(&call.id),
                        name: Some(&call.name),
                        ..CallFragment::default()
                    },
                )?;
                let arguments = serde_json::from_str::<Value>(&call.arguments)
                    .unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
                out.announce(index, arguments)?;
                out.finish(index)?;
            }
            Delta::Done {
                stop_reason,
                prompt_tokens,
                completion_tokens,
                cached_tokens,
            } => {
                out.end_run()?;
                if let Some(index) = self.reasoning.take() {
                    out.finish(index)?;
                }
                let usage = Usage::new()
                    .input_tokens(prompt_tokens)
                    .output_tokens(completion_tokens)
                    .cached_input_tokens(cached_tokens);
                return Ok(out.end(Finish {
                    usage,
                    reason: Some(finish_reason(&stop_reason)),
                    ..Finish::default()
                }));
            }
            Delta::Failed(reason) => return Err(ProviderError::Provider(reason)),
        }
        Ok(Flow::More)
    }
}

/// rig's normalised finish reason for our stop-reason string.
fn finish_reason(stop: &str) -> FinishReason {
    match stop {
        "stop" | "end_turn" => FinishReason::Stop,
        "length" | "max_tokens" => FinishReason::Length,
        "tool_calls" | "tool_use" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        other => FinishReason::Other(other.to_owned()),
    }
}

/// the reply document of a streamed turn: our frames carry no provider document.
#[derive(Debug, Default)]
pub struct NullDocument;

impl Serves<Completion> for NullDocument {}

impl Reassemble<Delta> for NullDocument {
    fn absorb(&mut self, _frame: &Delta) {}

    fn finish(self) -> Value {
        Value::Null
    }
}

/// carries our [`ChatRequest`] to a `sa` provider and its delta stream back as frames.
#[derive(Clone)]
pub struct ProviderTransport {
    provider: Arc<dyn Provider>,
}

impl fmt::Debug for ProviderTransport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ProviderTransport")
    }
}

impl Transport<ProviderWire> for ProviderTransport {
    fn send(&self, payload: ChatRequest, _exchange: Exchange) -> Opening<Delta> {
        let provider = Arc::clone(&self.provider);
        Opening::new(async move {
            let rx = provider
                .stream(payload)
                .await
                .map_err(|error| ProviderError::Provider(error.to_string()))?;
            let stream = futures_util::stream::unfold(rx, |mut rx| async move {
                let got = rx.recv().await;
                got.map(|delta| (Ok(delta), rx))
            });
            Ok(Opened::new(stream))
        })
    }
}

/// the model id a tool-name conversion can keep, or `None` when the provider name is empty.
pub fn tool_name(raw: &str) -> Option<ToolName> {
    ToolName::new(raw).ok()
}
