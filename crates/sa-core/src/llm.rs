//! openai-compatible model client.
//!
//! one `Provider` implementation on the wire, behind a trait so the agent loop can be driven
//! by a scripted provider in tests without touching the network.

use std::future::Future;
use std::pin::Pin;

use rig_core::completion::message::Message;
use rig_core::completion::{AssistantContent, CompletionRequest};
use serde::Serialize;
use serde_json::Value;

/// why a model call failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum LlmError {
    /// the request itself failed before a response arrived.
    #[error("http: {0}")]
    Http(String),
    /// the endpoint answered with a non-success status.
    #[error("model returned {status}: {body}")]
    Status {
        /// the http status code.
        status: u16,
        /// the response body.
        body: String,
    },
    /// the stream could not be parsed.
    #[error("malformed stream: {0}")]
    Stream(String),
    /// no api key or endpoint was configured.
    #[error("no credentials configured: {0}")]
    NoCredentials(String),
    /// the provider closed the stream before a completion arrived.
    #[error("provider closed the stream without a completion")]
    Truncated,
}

/// one tool offered to the model: its name, its description and its json schema.
#[derive(Debug, Clone, Serialize)]
#[non_exhaustive]
pub struct ToolSpec {
    /// the tool's name, as the model calls it.
    pub name: String,
    /// what the tool does, shown to the model.
    pub description: String,
    /// the json schema of the tool's arguments.
    pub parameters: Value,
}

impl ToolSpec {
    /// a tool offered to the model: its name, description and json schema.
    #[must_use]
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// one tool call the model asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ToolCall {
    /// the provider's id for the call, used to pair the result.
    pub id: String,
    /// the tool's name.
    pub name: String,
    /// the arguments as json text, exactly as the model wrote them.
    pub arguments: String,
}

impl ToolCall {
    /// one tool call the model asked for.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }
}

/// the handful of message shapes a turn builds, in rig's model. rig owns the type, the wire
/// and the pairing rules; these only spare every call site rig's fallible identifiers.
pub mod message {
    use super::{LlmError, ToolCall};
    use rig_core::completion::message::{
        AssistantMessage, DocumentSourceKind, Image, ImageMediaType, MimeType, ToolResultContent,
        UserContent,
    };
    use rig_core::completion::{AssistantContent, Message};

    /// a system message.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Message {
        Message::system(content)
    }

    /// a user message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Message {
        Message::user(content)
    }

    /// an assistant message.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Message {
        Message::assistant(content)
    }

    /// a user turn carrying images alongside its text.
    #[must_use]
    pub fn user_with_images(
        content: impl Into<String>,
        images: &[sa_proto::session::ImageAttachment],
    ) -> Message {
        let mut parts = vec![UserContent::text(content.into())];
        for image in images {
            parts.push(UserContent::image_url(image.data_url(), None, None));
        }
        Message::User { content: parts }
    }

    /// the assistant turn that requested tool calls. `content` may be empty.
    pub fn assistant_with_calls(content: &str, calls: &[ToolCall]) -> Result<Message, LlmError> {
        let mut parts = Vec::with_capacity(calls.len().saturating_add(1));
        if !content.is_empty() {
            parts.push(AssistantContent::text(content));
        }
        for call in calls {
            parts.push(AssistantContent::ToolCall(tool_call(call)?));
        }
        Ok(Message::Assistant(AssistantMessage::new(parts)))
    }

    /// the result of one tool call, addressed to the call that requested it.
    ///
    /// any pictures the call produced ride beside its text: an image is a content part, so
    /// this is the one way a model can be shown something in the middle of a turn.
    pub fn tool_result(
        call: &ToolCall,
        content: impl Into<String>,
        images: &[sa_proto::session::ImageAttachment],
    ) -> Result<Message, LlmError> {
        let mut parts = vec![ToolResultContent::text(content.into())];
        parts.extend(images.iter().map(image_part));
        Ok(Message::User {
            content: vec![UserContent::tool_result(
                super::rig_call_id(&call.id)?,
                super::tool_name(&call.name)?,
                parts,
            )],
        })
    }

    /// one attached picture, in rig's model. the bytes stay base64: the wire wants a data
    /// url, and decoding them here to encode them again is a round trip for nothing.
    fn image_part(image: &sa_proto::session::ImageAttachment) -> ToolResultContent {
        ToolResultContent::Image(Image {
            data: DocumentSourceKind::Base64(image.data.clone()),
            media_type: ImageMediaType::from_mime_type(&image.media_type),
            detail: None,
            native: None,
        })
    }

    fn tool_call(call: &ToolCall) -> Result<rig_core::completion::message::ToolCall, LlmError> {
        let arguments =
            serde_json::from_str(&call.arguments).unwrap_or_else(|_| serde_json::json!({}));
        Ok(rig_core::completion::message::ToolCall::new(
            super::rig_call_id(&call.id)?,
            rig_core::completion::message::ToolFunction::new(
                super::tool_name(&call.name)?,
                arguments,
            ),
        ))
    }
}

/// boxed future for model discovery.
pub type ModelsFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<ModelInfo>, LlmError>> + Send + 'a>>;

/// what a probe learned about a server's effort values.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct DiscoveredEfforts {
    /// the effort values the endpoint accepted, in the documented ladder order.
    pub levels: Vec<String>,
    /// the value whose behaviour matches the server's own default, if one does.
    pub default: Option<String>,
}

impl DiscoveredEfforts {
    /// the effort levels and the one the server defaults to.
    #[must_use]
    pub const fn new(levels: Vec<String>, default: Option<String>) -> Self {
        Self { levels, default }
    }
}

/// boxed future for effort discovery.
pub type EffortsFuture<'a> = Pin<Box<dyn Future<Output = DiscoveredEfforts> + Send + 'a>>;

/// what an endpoint says about a model it serves.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct ModelInfo {
    /// the model's id, as the endpoint names it.
    pub id: String,
    /// the model's context window, when the endpoint reports one. absent means unknown,
    /// which is not the same as a guessed default.
    pub context_limit: Option<u64>,
    /// the reasoning effort values the endpoint accepts for this model, in its own order.
    /// empty means it said nothing, and nothing is sent.
    pub effort_levels: Vec<String>,
    /// the level whose behaviour matches the server's own default, when one was probed. it
    /// is what a session uses until the operator chooses, so the client can show it.
    pub default_effort: Option<String>,
}

impl ModelInfo {
    /// what an endpoint says about a model it serves, with no default effort.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        context_limit: Option<u64>,
        effort_levels: Vec<String>,
    ) -> Self {
        Self {
            id: id.into(),
            context_limit,
            effort_levels,
            default_effort: None,
        }
    }

    /// the model with the effort level the server defaults to.
    #[must_use]
    pub fn with_default_effort(mut self, effort: impl Into<String>) -> Self {
        self.default_effort = Some(effort.into());
        self
    }
}

/// the effort values worth trying when an endpoint advertises none, least to most.
///
/// they are candidates, not a list: the probe keeps every name the endpoint accepts,
/// whether or not the model happens to think for a different number of tokens on the test
/// prompt. `ultra` is not in rig's typed `Effort` ladder, so probes send the raw wire field.
pub const EFFORT_CANDIDATES: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "ultra", "max",
];

/// how long a discovery request may take. it is a sentence-long call, not a turn.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// the context window an endpoint advertises for a model, under the shapes seen in the
/// wild. `max_model_len` is what a vllm-backed gateway reports, and it is the one rig's
/// typed listing drops, which is why this reads the raw payload.
#[must_use]
fn advertised_context(model: &Value) -> Option<u64> {
    const KEYS: [&str; 4] = [
        "max_model_len",
        "context_length",
        "max_context_length",
        "max_input_tokens",
    ];
    for key in KEYS {
        if let Some(limit) = model.get(key).and_then(Value::as_u64) {
            return Some(limit);
        }
    }
    for nested in ["top_provider", "meta"] {
        for key in KEYS {
            if let Some(limit) = model
                .get(nested)
                .and_then(|value| value.get(key))
                .and_then(Value::as_u64)
            {
                return Some(limit);
            }
        }
    }
    None
}

/// a model endpoint: the rig completion model for a model id, plus discovery.
pub trait Provider: Send + Sync {
    /// the rig completion model for `model`, ready for a run or a compaction call.
    fn model(&self, model: &str) -> rig_core::DynModel<rig_core::operation::Completion>;

    /// the models the endpoint actually serves. empty when unknown.
    fn list_models(&self) -> ModelsFuture<'_> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// the effort values this endpoint honours, asked of a server that publishes none.
    fn probe_efforts<'a>(&'a self, _model: &'a str) -> EffortsFuture<'a> {
        Box::pin(async { DiscoveredEfforts::default() })
    }

    /// the endpoint this provider speaks to, for keying what was learned about a server.
    ///
    /// empty when it has no endpoint of its own, which is what a scripted provider answers.
    /// the cache key has to come from the provider rather than the environment: the two can
    /// disagree, and a key taken from the wrong one lets one server's levels answer for
    /// another's.
    fn endpoint(&self) -> String {
        String::new()
    }
}

/// talks to any openai-compatible chat completions endpoint, through rig's provider.
///
/// the wire work — sse framing, tool-call deltas, retries, reasoning fields and probes — is
/// rig's client and wire. the one exception is the model listing, whose advertised context
/// window rig drops (see `list_models`).
pub struct OpenAiProvider {
    client: rig_core::providers::openai::OpenAI,
    /// the same endpoint over plain http, for the one read rig's typed listing cannot make:
    /// the fields a given server names its own way.
    http: wreq::Client,
    endpoint: String,
    api_key: String,
}

impl OpenAiProvider {
    /// a provider against `endpoint` using `api_key`.
    pub fn new(endpoint: impl Into<String>, api_key: impl Into<String>) -> Result<Self, LlmError> {
        let endpoint = endpoint.into();
        let api_key = api_key.into();
        let mut config = rig_core::providers::openai::OpenAIConfig::new(api_key.clone());
        config.base_url = endpoint.trim_end_matches('/').to_owned();
        let http = wreq::Client::builder()
            .timeout(PROBE_TIMEOUT)
            .build()
            .map_err(|err| LlmError::Http(err.to_string()))?;
        Ok(Self {
            client: config.client(),
            http,
            endpoint,
            api_key,
        })
    }

    /// reads `OPENAI_API_ENDPOINT` and the token from the environment.
    ///
    /// the token comes from `OPENAI_API_TOKEN`, or from the file `SA_TOKEN_FILE` names. a
    /// file is what a secret manager hands over, and reading it here means whatever starts
    /// the daemon needs no `sed` to take the value back out of it.
    pub fn from_env() -> Result<Self, LlmError> {
        let endpoint = std::env::var("OPENAI_API_ENDPOINT")
            .unwrap_or_else(|_| "https://api.openai.com/v1".to_owned());
        Self::new(endpoint, token_from_env()?)
    }

    /// asks the endpoint which effort values it honours, by sending the same probe with
    /// each candidate and once with no effort at all. the probe with no effort is the
    /// server's own default, which is what a value that changes nothing behaves like, and
    /// it is the only control every server answers: a made-up value is refused outright by
    /// a strict one, which would leave the whole list unknown. this is the only way to
    /// learn the levels from a server that publishes none.
    pub async fn discover_efforts(&self, model: &str) -> DiscoveredEfforts {
        use futures_util::future::join_all;

        // every probe goes at once: one at a time costs eight round-trips before the
        // operator can see the levels, and each is a sentence-long request.
        let control = self.probe_one(model, None);
        let candidates = EFFORT_CANDIDATES
            .iter()
            .map(|candidate| self.probe_one(model, Some(candidate)));
        let mut answered = join_all(std::iter::once(control).chain(candidates)).await;

        let Some(control) = answered.remove(0) else {
            // the probe itself failed: say nothing rather than invent a list.
            return DiscoveredEfforts::default();
        };
        let probed = EFFORT_CANDIDATES
            .iter()
            .zip(answered)
            .filter_map(|(candidate, profile)| {
                profile.map(|profile| ((*candidate).to_owned(), profile))
            })
            .collect();
        accepted_efforts(control, probed)
    }

    /// one probe: how much reasoning and answer text the model emits for this effort value,
    /// if it answers. reasoning length is the measure of effort; answer length breaks ties
    /// between levels that think the same amount. `None` sends no effort field, which is
    /// the server's own default and the control the candidates are measured against.
    async fn probe_one(&self, model: &str, effort: Option<&str>) -> Option<Profile> {
        let mut request = CompletionRequest::new(Message::user(
            "Think it through, then answer: what is 17*23?",
        ))
        .max_tokens(96)
        .temperature(0.0);
        if let Some(effort) = effort {
            request = request.additional_params(serde_json::json!({"reasoning_effort": effort}));
        }
        let response = self.client.chat(model).call(request).await.ok()?;
        let mut reasoning = 0_usize;
        let mut content = 0_usize;
        for part in &response.choice {
            match part {
                AssistantContent::Reasoning(text) => {
                    reasoning = reasoning.saturating_add(text.text.chars().count());
                }
                AssistantContent::Text(text) => {
                    content = content.saturating_add(text.text.chars().count());
                }
                _ => {}
            }
        }
        Some(Profile { reasoning, content })
    }

    /// the models the endpoint serves, read from the raw payload: rig's typed listing keeps
    /// the ids but drops `max_model_len`, which is the only field a vllm-backed gateway
    /// reports the window in, and a window no client can see is one the bar cannot draw.
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        let url = format!("{}/models", self.endpoint.trim_end_matches('/'));
        let response = self
            .http
            .get(&url)
            .bearer_auth(&self.api_key)
            .send()
            .await
            .map_err(|err| LlmError::Http(err.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            return Err(LlmError::Status {
                status: status.as_u16(),
                body: response.text().await.unwrap_or_default(),
            });
        }
        let body: Value = response
            .json()
            .await
            .map_err(|err| LlmError::Http(err.to_string()))?;
        Ok(body
            .get("data")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|model| {
                        let id = model.get("id").and_then(Value::as_str)?;
                        Some(ModelInfo {
                            id: id.to_owned(),
                            context_limit: advertised_context(model),
                            // the endpoint publishes no effort list; the daemon probes it.
                            effort_levels: Vec::new(),
                            default_effort: None,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

/// what one probe measured: how much the model thought, and how much it then said.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub struct Profile {
    /// reasoning characters. this is the measure of effort: a level that thinks harder
    /// emits more of it.
    pub reasoning: usize,
    /// answer characters, which separates levels that reason the same amount.
    pub content: usize,
}

/// the probed effort levels, remembered so a server is asked once rather than on every
/// start. a cache is a plain json file keyed by endpoint and model.
#[derive(Debug)]
pub struct EffortCache {
    path: std::path::PathBuf,
}

impl EffortCache {
    /// a cache backed by the json file at `path`, read on first use.
    #[must_use]
    pub const fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    fn read(&self) -> std::collections::BTreeMap<String, DiscoveredEfforts> {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|body| serde_json::from_str(&body).ok())
            .unwrap_or_default()
    }

    /// what was learned about this endpoint and model, if anything was.
    #[must_use]
    pub fn get(&self, endpoint: &str, model: &str) -> Option<DiscoveredEfforts> {
        self.read().remove(&effort_key(endpoint, model))
    }

    /// records what was learned, so the next start needs no probe.
    pub fn remember(&self, endpoint: &str, model: &str, found: &DiscoveredEfforts) {
        let mut all = self.read();
        all.insert(effort_key(endpoint, model), found.clone());
        if let Some(parent) = self.path.parent() {
            drop(std::fs::create_dir_all(parent));
        }
        if let Ok(body) = serde_json::to_string_pretty(&all) {
            drop(std::fs::write(&self.path, body));
        }
    }
}

/// the cache key: the same model on another endpoint is another question.
#[must_use]
pub fn effort_key(endpoint: &str, model: &str) -> String {
    // the version prefix retires entries written by the old behaviour-clustering probe:
    // those dropped accepted aliases and must be re-probed.
    format!("v2|{endpoint}|{model}")
}

/// turns accepted probes into the endpoint's effort list, ordered from least to most.
///
/// every candidate the endpoint answered is kept: accepting a value is what makes it an
/// available level, even when two names happen to behave the same on the probe prompt. the
/// default is named only when exactly one accepted value matches the unknown-value control,
/// because several aliases behaving alike cannot tell us which one the server defaults to.
#[must_use]
pub fn accepted_efforts(control: Profile, probed: Vec<(String, Profile)>) -> DiscoveredEfforts {
    let mut levels: Vec<String> = probed.iter().map(|(name, _)| name.clone()).collect();
    levels.sort_by_key(|name| {
        EFFORT_CANDIDATES
            .iter()
            .position(|candidate| candidate == name)
            .unwrap_or(usize::MAX)
    });

    // the server's default is the one accepted value whose behaviour matches the control.
    // when several aliases behave the same on the probe prompt, guessing one would be a
    // lie, so leave the default unknown and let the operator's configured default stand.
    let mut matches: Vec<String> = probed
        .into_iter()
        .filter(|(_, profile)| *profile == control)
        .map(|(name, _)| name)
        .collect();
    let default = if matches.len() == 1 {
        matches.pop()
    } else {
        None
    };
    DiscoveredEfforts { levels, default }
}

/// rig's identifiers are newtypes that refuse an empty string, so building one is a step
/// that can fail rather than a cast.
fn rig_call_id(raw: &str) -> Result<rig_core::completion::message::CallId, LlmError> {
    rig_core::completion::message::ProviderCallId::new(raw)
        .map(rig_core::completion::message::CallId::from)
        .ok_or_else(|| LlmError::Stream(format!("empty call id: {raw:?}")))
}

fn tool_name(raw: &str) -> Result<rig_core::completion::message::ToolName, LlmError> {
    rig_core::completion::message::ToolName::new(raw)
        .map_err(|err| LlmError::Stream(format!("invalid tool name {raw:?}: {err}")))
}

impl Provider for OpenAiProvider {
    fn endpoint(&self) -> String {
        self.endpoint.clone()
    }

    fn probe_efforts<'a>(&'a self, model: &'a str) -> EffortsFuture<'a> {
        Box::pin(async move { self.discover_efforts(model).await })
    }

    fn list_models(&self) -> ModelsFuture<'_> {
        Box::pin(async move { self.list_models().await })
    }

    fn model(&self, model: &str) -> rig_core::DynModel<rig_core::operation::Completion> {
        self.client.chat(model).erase()
    }
}

/// the token, from the environment or from the file `SA_TOKEN_FILE` names.
pub fn token_from_env() -> Result<String, LlmError> {
    if let Ok(token) = std::env::var("OPENAI_API_TOKEN") {
        let token = token.trim().to_owned();
        if !token.is_empty() {
            return Ok(token);
        }
    }
    let Some(path) = std::env::var_os("SA_TOKEN_FILE") else {
        return Err(LlmError::NoCredentials(
            "SA_TOKEN_FILE is not set".to_owned(),
        ));
    };
    let raw = std::fs::read_to_string(&path)
        .map_err(|err| LlmError::NoCredentials(format!("{}: {err}", path.display())))?;
    token_from_file(&raw)
        .ok_or_else(|| LlmError::NoCredentials(format!("{}: not a token file", path.display())))
}

/// a token file is either the token itself or an environment file that holds one.
///
/// a secret manager writes `KEY=value` lines, which is why the value is taken out of the
/// line here rather than by a shell: the daemon is the only thing that has to know the
/// format.
#[must_use]
pub fn token_from_file(raw: &str) -> Option<String> {
    let mut bare = None;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line.split_once('=') {
            Some((key, value)) if matches!(key.trim(), "OPENAI_API_TOKEN" | "VLLM_API_KEY") => {
                let value = value.trim().trim_matches(['"', '\'']).trim();
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
            Some(_) => {}
            None => {
                if bare.is_none() {
                    bare = Some(line.to_owned());
                }
            }
        }
    }
    bare
}

#[cfg(test)]
mod token_tests {
    use super::token_from_file;

    #[test]
    fn an_environment_file_yields_the_value() {
        let raw = "OTHER=1\nVLLM_API_KEY=sk-abc123\n";
        assert_eq!(token_from_file(raw).as_deref(), Some("sk-abc123"));
    }

    #[test]
    fn a_bare_token_is_the_token() {
        assert_eq!(token_from_file("sk-bare\n").as_deref(), Some("sk-bare"));
    }

    #[test]
    fn quotes_comments_and_blanks_are_not_part_of_it() {
        let raw = "# a comment\n\nOPENAI_API_TOKEN=\"sk-quoted\"\n";
        assert_eq!(token_from_file(raw).as_deref(), Some("sk-quoted"));
    }

    #[test]
    fn a_file_with_no_token_is_none() {
        assert_eq!(token_from_file("SOMETHING=else\n"), None);
        assert_eq!(token_from_file(""), None);
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;

    #[test]
    fn a_tool_result_names_the_call_and_the_tool_it_answers() {
        let call = ToolCall {
            id: "c1".to_owned(),
            name: "read".to_owned(),
            arguments: "{\"path\":\"a\"}".to_owned(),
        };
        let assistant = message::assistant_with_calls("calling", std::slice::from_ref(&call))
            .expect("assistant");
        let result = message::tool_result(&call, "file body", &[]).expect("result");

        // the result must name the call and the tool it answers, or the model re-issues it.
        let rendered = format!("{result:?}");
        assert!(rendered.contains("file body"), "{rendered}");
        assert!(rendered.contains("read"), "{rendered}");
        assert!(rendered.contains("c1"), "{rendered}");
        assert!(matches!(
            assistant,
            rig_core::completion::Message::Assistant(_)
        ));
    }

    #[test]
    fn the_window_is_read_under_every_name_an_endpoint_uses() {
        // a vllm-backed gateway reports only `max_model_len`, which is the shape that was
        // lost: reading `context_length` alone left the bar with no window to draw.
        let gateway = serde_json::json!({"id": "m", "object": "model", "max_model_len": 1_048_576});
        assert_eq!(advertised_context(&gateway), Some(1_048_576));

        let openrouter = serde_json::json!({"id": "m", "context_length": 128_000});
        assert_eq!(advertised_context(&openrouter), Some(128_000));

        let nested = serde_json::json!({"id": "m", "top_provider": {"context_length": 32_000}});
        assert_eq!(advertised_context(&nested), Some(32_000));

        let silent = serde_json::json!({"id": "m"});
        assert_eq!(advertised_context(&silent), None, "no window is invented");
    }
}

#[cfg(test)]
mod effort_tests {
    use super::*;

    #[test]
    fn every_accepted_probe_is_kept_even_when_behaviour_matches() {
        let control = Profile {
            reasoning: 116,
            content: 117,
        };
        let probed = vec![
            (
                "none".to_owned(),
                Profile {
                    reasoning: 0,
                    content: 495,
                },
            ),
            (
                "low".to_owned(),
                Profile {
                    reasoning: 116,
                    content: 113,
                },
            ),
            ("high".to_owned(), control),
            (
                "max".to_owned(),
                Profile {
                    reasoning: 409,
                    content: 221,
                },
            ),
            ("minimal".to_owned(), control),
            ("medium".to_owned(), control),
            ("xhigh".to_owned(), control),
            ("ultra".to_owned(), control),
        ];

        let found = accepted_efforts(control, probed);
        assert_eq!(
            found.default, None,
            "several accepted names behave like the control, so none is uniquely the default"
        );
        assert_eq!(
            found.levels,
            ["none", "minimal", "low", "medium", "high", "xhigh", "ultra", "max"],
            "every accepted name is listed in the documented ladder order"
        );
    }

    #[test]
    fn a_unique_match_is_the_default() {
        let control = Profile {
            reasoning: 100,
            content: 100,
        };
        let found = accepted_efforts(
            control,
            vec![
                (
                    "low".to_owned(),
                    Profile {
                        reasoning: 40,
                        content: 100,
                    },
                ),
                ("high".to_owned(), control),
            ],
        );
        assert_eq!(found.default.as_deref(), Some("high"));
        assert_eq!(found.levels, ["low", "high"]);
    }

    #[test]
    fn a_server_that_ignores_everything_still_lists_the_accepted_names() {
        let control = Profile {
            reasoning: 100,
            content: 100,
        };
        let found = accepted_efforts(
            control,
            vec![("low".to_owned(), control), ("high".to_owned(), control)],
        );
        assert_eq!(found.default, None, "two matches do not pick one");
        assert_eq!(found.levels, ["low", "high"]);
    }

    #[test]
    fn a_failed_probe_yields_nothing() {
        let found = accepted_efforts(
            Profile {
                reasoning: 1,
                content: 1,
            },
            Vec::new(),
        );
        assert!(found.levels.is_empty(), "a failed probe invents nothing");
        assert!(found.default.is_none());
    }
}
