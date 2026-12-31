//! openai-compatible model client.
//!
//! one `Provider` implementation on the wire, behind a trait so the agent loop can be driven
//! by a scripted provider in tests without touching the network.

use std::future::Future;
use std::pin::Pin;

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
    /// the provider configuration was invalid.
    #[error("config: {0}")]
    Config(String),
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

/// what an endpoint says about a model it serves.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct ModelInfo {
    /// the model's id, as the endpoint names it.
    pub id: String,
    /// the model's context window, when the endpoint reports one. absent means unknown,
    /// which is not the same as a guessed default.
    pub context_limit: Option<u64>,
    /// the reasoning effort level names offered for this model, in order from least to most.
    pub effort_levels: Vec<String>,
    /// the level a session uses until the operator chooses, when known.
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

/// the effort levels this client offers and the numeric score each sends as
/// `reasoning_effort`.
///
/// the endpoint takes a score from 1 to 100; these are the levels the operator sees, mapped
/// to the scores the model is tuned for. the mapping is fixed rather than probed: the
/// endpoint does not advertise it, and behaviour on a short probe cannot tell aliases apart.
pub const EFFORT_LEVELS: [(&str, u8); 4] =
    [("low", 50), ("medium", 62), ("high", 75), ("max", 100)];

/// the effort level a session starts on until the operator chooses another.
pub const DEFAULT_EFFORT_LEVEL: &str = "high";

/// the offered effort level names, in order from least to most.
#[must_use]
pub fn effort_levels() -> Vec<String> {
    EFFORT_LEVELS
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect()
}

/// the numeric score a level name sends on the wire.
#[must_use]
pub fn effort_score(level: &str) -> Option<u8> {
    EFFORT_LEVELS
        .iter()
        .find_map(|(name, score)| (*name == level).then_some(*score))
}

/// how long a request to the endpoint for its model list may take.
const HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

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
    fn model(
        &self,
        model: &str,
    ) -> Result<rig_core::DynModel<rig_core::operation::Completion>, LlmError>;

    /// the models the endpoint actually serves. empty when unknown.
    fn list_models(&self) -> ModelsFuture<'_> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// one provider selection this build's rig knows, for the operator to choose.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct SupportedProvider {
    /// the canonical `vendor/format` selection.
    pub selection: String,
    /// the vendor name.
    pub vendor: String,
    /// the protocol family: `openai`, `anthropic` or `gemini`.
    pub format: String,
    /// the environment variables rig reads the key from, in order.
    pub api_key_envs: Vec<String>,
    /// whether the provider requires a credential.
    pub requires_credential: bool,
    /// the provider's default base url.
    pub default_base_url: String,
}

/// every provider selection this build registers with rig, sorted by selection.
#[must_use]
pub fn supported_providers() -> Vec<SupportedProvider> {
    let mut out: Vec<SupportedProvider> = rig_core::providers::registry::ProviderId::all()
        .map(|id| {
            let default_base_url = id
                .config("")
                .map(|config| config.base_url().to_owned())
                .unwrap_or_default();
            SupportedProvider {
                selection: id.to_string(),
                vendor: id.vendor().to_owned(),
                format: id
                    .format()
                    .map(|format| format.as_str().to_owned())
                    .unwrap_or_default(),
                api_key_envs: id.api_key_envs().into_iter().map(str::to_owned).collect(),
                requires_credential: id.requires_credential(),
                default_base_url,
            }
        })
        .collect();
    out.sort_by(|left, right| left.selection.cmp(&right.selection));
    out
}

/// the api key for a profile: from the file `token_file` names when set, otherwise from the
/// profile's `api_key_env`, otherwise from the provider's own environment variables.
pub fn credential_from_profile(profile: &sa_paths::ProviderProfile) -> Result<String, LlmError> {
    let selection = profile.selection();
    let id = rig_core::providers::registry::ProviderId::resolve(&selection)
        .map_err(|err| LlmError::Config(format!("{selection}: {err}")))?;
    let token_file = profile.token_file.trim();
    if !token_file.is_empty() {
        let raw = std::fs::read_to_string(token_file)
            .map_err(|err| LlmError::NoCredentials(format!("{token_file}: {err}")))?;
        return token_from_file(&raw)
            .ok_or_else(|| LlmError::NoCredentials(format!("{token_file}: not a token file")));
    }
    let mut tried: Vec<String> = Vec::new();
    if profile.api_key_env.trim().is_empty() {
        tried.extend(id.api_key_envs().into_iter().map(str::to_owned));
        if id.vendor() == "openai" {
            // the api key variable the daemon accepted before providers became managed.
            if !tried.iter().any(|name| name == "OPENAI_API_TOKEN") {
                tried.push("OPENAI_API_TOKEN".to_owned());
            }
        }
    } else {
        tried.push(profile.api_key_env.trim().to_owned());
    }
    for name in &tried {
        if let Ok(token) = std::env::var(name) {
            let token = token.trim().to_owned();
            if !token.is_empty() {
                return Ok(token);
            }
        }
    }
    if id.requires_credential() {
        return Err(LlmError::NoCredentials(format!(
            "{selection}: set {} or configure a token file",
            tried.join(" or ")
        )));
    }
    Ok(String::new())
}

/// a provider backed by rig's own provider registry: every openai-, anthropic- and
/// gemini-shaped provider rig supports, with the profile's endpoint and typed options.
pub struct RigProvider {
    config: rig_core::providers::registry::ProviderConfig,
    id: rig_core::providers::registry::ProviderId,
    http: rig_core::http_client::DynHttpClient,
    raw_http: wreq::Client,
    endpoint: String,
    api_key: String,
}

impl RigProvider {
    /// a provider against an openai-compatible `endpoint` using `api_key`, for tests and
    /// bootstrap callers that already hold both.
    pub fn new(endpoint: impl Into<String>, api_key: impl Into<String>) -> Result<Self, LlmError> {
        let endpoint = endpoint.into();
        let api_key = api_key.into();
        let id = rig_core::providers::registry::ProviderId::new(
            "openai",
            rig_core::providers::registry::Format::OpenAi,
        )
        .ok_or_else(|| LlmError::Config("openai is not a registered provider".to_owned()))?;
        let mut config = rig_core::providers::openai::OpenAIConfig::new(api_key.clone());
        config.base_url = endpoint.trim_end_matches('/').to_owned();
        config.route = Some(rig_core::providers::openai::Route::Chat);
        Self::build(
            rig_core::providers::registry::ProviderConfig::OpenAi(config),
            &id,
            endpoint,
            api_key,
            HTTP_TIMEOUT,
        )
    }

    /// a provider built from one managed profile.
    pub fn from_profile(
        profile: &sa_paths::ProviderProfile,
        http_timeout: std::time::Duration,
    ) -> Result<Self, LlmError> {
        let selection = profile.selection();
        let id = rig_core::providers::registry::ProviderId::resolve(&selection)
            .map_err(|err| LlmError::Config(format!("{selection}: {err}")))?;
        if !id.is_registered() {
            return Err(LlmError::Config(format!(
                "{selection}: rig cannot configure this catalog-only provider"
            )));
        }
        let api_key = credential_from_profile(profile)?;
        let mut config = id
            .config(api_key.clone())
            .ok_or_else(|| LlmError::Config(format!("{selection}: no provider configuration")))?;
        let base_url = profile.base_url.trim();
        if !base_url.is_empty() {
            let parsed = url::Url::parse(base_url)
                .map_err(|err| LlmError::Config(format!("base url {base_url}: {err}")))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(LlmError::Config(format!(
                    "base url {base_url}: only http and https are supported"
                )));
            }
            config = config.with_base_url(base_url);
        }
        config = apply_profile_options(config, profile)?;
        let endpoint = config.base_url().trim_end_matches('/').to_owned();
        Self::build(config, &id, endpoint, api_key, http_timeout)
    }

    fn build(
        config: rig_core::providers::registry::ProviderConfig,
        id: &rig_core::providers::registry::ProviderId,
        endpoint: String,
        api_key: String,
        http_timeout: std::time::Duration,
    ) -> Result<Self, LlmError> {
        let raw_http = wreq::Client::builder()
            .timeout(http_timeout)
            .build()
            .map_err(|err| LlmError::Http(err.to_string()))?;
        Ok(Self {
            config,
            id: *id,
            http: rig_reqwest::shared(),
            raw_http,
            endpoint,
            api_key,
        })
    }

    /// the models the endpoint serves, read from the raw payload for openai-shaped providers:
    /// rig's typed listing keeps the ids but drops `max_model_len`, which is the only field a
    /// vllm-backed gateway reports the window in. other families read rig's built-in catalog.
    pub async fn list_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        if self.id.format() == Some(rig_core::providers::registry::Format::OpenAi) {
            return self.list_openai_models().await;
        }
        let catalog = rig_core::catalog::Catalog::builtin();
        let levels = effort_levels();
        let default_effort = Some(DEFAULT_EFFORT_LEVEL.to_owned());
        let models: Vec<ModelInfo> = catalog
            .iter()
            .filter(|spec| spec.provider == self.id || spec.provider.vendor() == self.id.vendor())
            .map(|spec| ModelInfo {
                id: spec.id.clone(),
                context_limit: spec.context_window.map(u64::from),
                effort_levels: levels.clone(),
                default_effort: default_effort.clone(),
            })
            .collect();
        Ok(models)
    }

    async fn list_openai_models(&self) -> Result<Vec<ModelInfo>, LlmError> {
        let url = format!("{}/models", self.endpoint.trim_end_matches('/'));
        let response = self
            .raw_http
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
                            effort_levels: effort_levels(),
                            default_effort: Some(DEFAULT_EFFORT_LEVEL.to_owned()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }
}

/// applies a profile's typed provider options to the preset rig built from its selection.
fn apply_profile_options(
    mut config: rig_core::providers::registry::ProviderConfig,
    profile: &sa_paths::ProviderProfile,
) -> Result<rig_core::providers::registry::ProviderConfig, LlmError> {
    match &mut config {
        rig_core::providers::registry::ProviderConfig::OpenAi(openai) => {
            let route = profile.route.trim().to_ascii_lowercase();
            match route.as_str() {
                "" => {}
                "chat" => openai.route = Some(rig_core::providers::openai::Route::Chat),
                "responses" => openai.route = Some(rig_core::providers::openai::Route::Responses),
                other => {
                    return Err(LlmError::Config(format!(
                        "route {other:?}: expected chat or responses"
                    )));
                }
            }
            if !profile.api_version.trim().is_empty() {
                openai.api_version = Some(profile.api_version.trim().to_owned());
            }
            if !profile.account_id.trim().is_empty() {
                openai.account_id = Some(profile.account_id.trim().to_owned());
            }
        }
        rig_core::providers::registry::ProviderConfig::Anthropic(anthropic) => {
            if !profile.anthropic_version.trim().is_empty() {
                anthropic.version = profile.anthropic_version.trim().to_owned();
            }
            for beta in &profile.anthropic_betas {
                let beta = beta.trim();
                if !beta.is_empty() {
                    anthropic.betas.push(beta.to_owned());
                }
            }
        }
        rig_core::providers::registry::ProviderConfig::Gemini(_) => {}
    }
    Ok(config)
}

impl Provider for RigProvider {
    fn list_models(&self) -> ModelsFuture<'_> {
        Box::pin(async move { Self::list_models(self).await })
    }

    fn model(
        &self,
        model: &str,
    ) -> Result<rig_core::DynModel<rig_core::operation::Completion>, LlmError> {
        let facts = rig_core::catalog::Catalog::builtin().facts(self.id, model);
        Ok(self
            .config
            .completion_model(model, self.http.clone(), facts))
    }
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

/// whether an environment-file key names a credential rather than unrelated config.
fn credential_key(key: &str) -> bool {
    key == "OPENAI_API_TOKEN" || key.ends_with("_API_KEY") || key.ends_with("_API_TOKEN")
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
            Some((key, value)) if credential_key(key.trim()) => {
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
        let raw = "OTHER=1\nCLANKERS_API_KEY=sk-abc123\n";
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
    fn the_effort_ladder_is_hard_coded_to_numeric_scores() {
        assert_eq!(effort_levels(), ["low", "medium", "high", "max"]);
        assert_eq!(effort_score("low"), Some(50));
        assert_eq!(effort_score("medium"), Some(62));
        assert_eq!(effort_score("high"), Some(75));
        assert_eq!(effort_score("max"), Some(100));
        assert_eq!(effort_score("unknown"), None);
        assert_eq!(DEFAULT_EFFORT_LEVEL, "high");
    }
}
