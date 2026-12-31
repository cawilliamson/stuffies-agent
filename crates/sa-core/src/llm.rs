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
    /// whether the provider requires a credential.
    pub requires_credential: bool,
    /// the provider's default base url.
    pub default_base_url: String,
    /// the provider's default api-version parameter, when one applies.
    pub default_api_version: String,
    /// the provider's default anthropic-version header, when one applies.
    pub default_anthropic_version: String,
}

/// every provider selection this build registers with rig, sorted by selection.
#[must_use]
pub fn supported_providers() -> Vec<SupportedProvider> {
    let mut out: Vec<SupportedProvider> = rig_core::providers::registry::ProviderId::all()
        .map(|id| {
            let preset = id.config("");
            let default_base_url = preset
                .as_ref()
                .map(|config| config.base_url().to_owned())
                .unwrap_or_default();
            let (default_api_version, default_anthropic_version) = match preset.as_ref() {
                Some(rig_core::providers::registry::ProviderConfig::OpenAi(openai)) => (
                    openai.api_version.clone().unwrap_or_default(),
                    String::new(),
                ),
                Some(rig_core::providers::registry::ProviderConfig::Anthropic(anthropic)) => {
                    (String::new(), anthropic.version.clone())
                }
                _ => (String::new(), String::new()),
            };
            SupportedProvider {
                selection: id.to_string(),
                vendor: id.vendor().to_owned(),
                format: id
                    .format()
                    .map(|format| format.as_str().to_owned())
                    .unwrap_or_default(),
                requires_credential: id.requires_credential(),
                default_base_url,
                default_api_version,
                default_anthropic_version,
            }
        })
        .collect();
    out.sort_by(|left, right| left.selection.cmp(&right.selection));
    out
}

/// the api key for a profile, read from the managed configuration. empty when the provider
/// does not require a credential; an error when it does and none is configured.
pub fn credential_from_profile(profile: &sa_paths::ProviderProfile) -> Result<String, LlmError> {
    let selection = profile.selection();
    let id = rig_core::providers::registry::ProviderId::resolve(&selection)
        .map_err(|err| LlmError::Config(format!("{selection}: {err}")))?;
    let key = profile.api_key.trim().to_owned();
    if key.is_empty() && id.requires_credential() {
        return Err(LlmError::NoCredentials(format!(
            "{selection}: no api key configured"
        )));
    }
    Ok(key)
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
        let mut request = self.raw_http.get(&url);
        let auth = match &self.config {
            rig_core::providers::registry::ProviderConfig::OpenAi(openai) => openai.auth,
            _ => rig_core::providers::openai::wire::Auth::Bearer,
        };
        request = match auth {
            rig_core::providers::openai::wire::Auth::ApiKeyHeader => {
                request.header("api-key", &self.api_key)
            }
            rig_core::providers::openai::wire::Auth::Bearer
            | rig_core::providers::openai::wire::Auth::OptionalBearer => {
                if self.api_key.is_empty() {
                    request
                } else {
                    request.bearer_auth(&self.api_key)
                }
            }
        };
        let response = request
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

    /// checks the endpoint answers and accepts the credential, returning the model ids the
    /// endpoint listed. used by the non-blocking provider verification job.
    pub async fn verify(&self) -> Result<Vec<String>, LlmError> {
        match &self.config {
            rig_core::providers::registry::ProviderConfig::OpenAi(_) => {
                let models = self.list_openai_models().await?;
                Ok(models.into_iter().map(|model| model.id).collect())
            }
            rig_core::providers::registry::ProviderConfig::Anthropic(anthropic) => {
                self.verify_anthropic(anthropic).await
            }
            rig_core::providers::registry::ProviderConfig::Gemini(gemini) => {
                self.verify_gemini(gemini).await
            }
        }
    }

    async fn verify_anthropic(
        &self,
        anthropic: &rig_core::providers::anthropic::AnthropicConfig,
    ) -> Result<Vec<String>, LlmError> {
        let base = anthropic.base_url.trim_end_matches('/');
        let url = if base.ends_with("/v1") {
            format!("{base}/models")
        } else {
            format!("{base}/v1/models")
        };
        let mut request = self
            .raw_http
            .get(&url)
            .header("anthropic-version", &anthropic.version);
        if !anthropic.betas.is_empty() {
            request = request.header("anthropic-beta", anthropic.betas.join(","));
        }
        request = match anthropic.dialect.quirks.auth {
            rig_core::providers::anthropic::wire::Auth::OptionalBearer => {
                if self.api_key.is_empty() {
                    request
                } else {
                    request.bearer_auth(&self.api_key)
                }
            }
            rig_core::providers::anthropic::wire::Auth::ApiKey => {
                request.header("x-api-key", &self.api_key)
            }
        };
        let response = request
            .send()
            .await
            .map_err(|err| LlmError::Http(err.to_string()))?;
        let ids = read_model_ids(response, &["data"]).await?;
        Ok(ids)
    }

    async fn verify_gemini(
        &self,
        gemini: &rig_core::providers::gemini::GeminiConfig,
    ) -> Result<Vec<String>, LlmError> {
        let base = gemini.base_url.trim_end_matches('/');
        let url = if base.ends_with("/v1beta") {
            format!("{base}/models")
        } else {
            format!("{base}/v1beta/models")
        };
        let response = self
            .raw_http
            .get(&url)
            .header("x-goog-api-key", gemini.api_key.expose())
            .send()
            .await
            .map_err(|err| LlmError::Http(err.to_string()))?;
        let ids = read_model_ids(response, &["models"]).await?;
        Ok(ids
            .into_iter()
            .map(|id| {
                id.strip_prefix("models/")
                    .map_or_else(|| id.clone(), str::to_owned)
            })
            .collect())
    }
}

/// reads model ids from a successful list response under the named collection, reporting a
/// non-success status with its body.
async fn read_model_ids(
    response: wreq::Response,
    collections: &[&str],
) -> Result<Vec<String>, LlmError> {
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
    for collection in collections {
        let Some(items) = body.get(*collection).and_then(Value::as_array) else {
            continue;
        };
        return Ok(items
            .iter()
            .filter_map(|item| {
                item.get("id")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect());
    }
    Ok(Vec::new())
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
