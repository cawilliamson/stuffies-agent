//! managed provider profiles and the live provider they select.
//!
//! the daemon starts even when the active profile cannot be built (a missing api key is the
//! usual reason), so the operator can reach the provider manager and fix it. an unavailable
//! provider reports the reason on the first model call rather than refusing the start.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use sa_paths::{AppConfig, ConfigError, ProviderProfile};
use serde::{Deserialize, Serialize};

use crate::llm::{
    effort_levels, LlmError, ModelInfo, ModelsFuture, Provider, RigProvider, SupportedProvider,
    DEFAULT_EFFORT_LEVEL,
};

/// why a provider management operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProviderError {
    /// the requested profile or field value was invalid.
    #[error("{0}")]
    Invalid(String),
    /// the configuration file could not be written.
    #[error("config: {0}")]
    Config(#[from] ConfigError),
}

/// one provider profile as the tui sees it: everything except the api key, with whether a
/// key is configured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ProviderSummary {
    /// the profile's unique name.
    pub id: String,
    /// the rig provider vendor.
    pub vendor: String,
    /// the protocol family.
    pub format: String,
    /// the default model for new sessions.
    pub model: String,
    /// the endpoint override, when any.
    pub base_url: String,
    /// whether an api key is configured for this profile.
    pub has_api_key: bool,
    /// the openai-family completion route override.
    pub route: String,
    /// azure's api-version query parameter.
    pub api_version: String,
    /// the account id a gateway requires beside the key.
    pub account_id: String,
    /// the anthropic-version header override.
    pub anthropic_version: String,
    /// anthropic beta flags.
    pub anthropic_betas: Vec<String>,
}

/// the provider manager's view, as the tui reads it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ProviderList {
    /// the active profile's id.
    pub active: String,
    /// the configured profiles, sorted by id, without their api keys.
    pub profiles: Vec<ProviderSummary>,
    /// every provider selection rig knows, sorted by selection.
    pub supported: Vec<SupportedProvider>,
    /// the managed configuration file's path.
    pub config_path: String,
    /// why the active profile could not be built, when it could not.
    pub error: Option<String>,
}

/// a provider that could not be built: every model call reports why.
struct UnavailableProvider {
    reason: String,
}

impl Provider for UnavailableProvider {
    fn model(
        &self,
        _model: &str,
    ) -> Result<rig_core::DynModel<rig_core::operation::Completion>, LlmError> {
        Err(LlmError::NoCredentials(self.reason.clone()))
    }

    fn list_models(&self) -> ModelsFuture<'_> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// the live provider registry: profile crud, persistence and model discovery.
pub struct ProviderRegistry {
    config: Mutex<AppConfig>,
    path: PathBuf,
    current: RwLock<Arc<dyn Provider>>,
    models: Arc<Mutex<Vec<ModelInfo>>>,
    active_error: Mutex<Option<String>>,
    http_timeout: Duration,
}

impl ProviderRegistry {
    /// a registry over `config`, persisted at `path`, with the active provider built now.
    #[must_use]
    pub fn new(config: AppConfig, path: PathBuf, http_timeout: Duration) -> Self {
        let registry = Self {
            config: Mutex::new(config),
            path,
            current: RwLock::new(Arc::new(UnavailableProvider {
                reason: "no provider configured".to_owned(),
            })),
            models: Arc::new(Mutex::new(Vec::new())),
            active_error: Mutex::new(None),
            http_timeout,
        };
        registry.rebuild_active();
        registry
    }

    /// the shared model catalog the manager reads.
    #[must_use]
    pub fn models(&self) -> Arc<Mutex<Vec<ModelInfo>>> {
        Arc::clone(&self.models)
    }

    /// the managed configuration file this registry saves to.
    #[must_use]
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// the configured profiles and the providers rig supports.
    #[must_use]
    pub fn view(&self) -> ProviderList {
        let config = self
            .config
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        let active = if config.profile(&config.providers.active).is_some() {
            config.providers.active.clone()
        } else {
            config
                .active_profile()
                .map(|profile| profile.id.clone())
                .unwrap_or_default()
        };
        let profiles = config
            .providers
            .profiles
            .iter()
            .map(|profile| ProviderSummary {
                id: profile.id.clone(),
                vendor: profile.vendor.clone(),
                format: profile.format.clone(),
                model: profile.model.clone(),
                base_url: profile.base_url.clone(),
                has_api_key: !profile.api_key.trim().is_empty(),
                route: profile.route.clone(),
                api_version: profile.api_version.clone(),
                account_id: profile.account_id.clone(),
                anthropic_version: profile.anthropic_version.clone(),
                anthropic_betas: profile.anthropic_betas.clone(),
            })
            .collect();
        ProviderList {
            active,
            profiles,
            supported: crate::llm::supported_providers(),
            config_path: self.path.display().to_string(),
            error: self
                .active_error
                .lock()
                .ok()
                .and_then(|guard| guard.clone()),
        }
    }

    /// replaces or adds a profile, persists the config and rebuilds the active provider when
    /// the profile is the active one.
    pub fn save(&self, mut profile: ProviderProfile) -> Result<ProviderList, ProviderError> {
        let mut next = self
            .config
            .lock()
            .map(|guard| guard.clone())
            .map_err(|err| ProviderError::Invalid(format!("config lock is poisoned: {err}")))?;
        if profile.api_key.trim().is_empty() {
            if let Some(existing) = next.profile(&profile.id) {
                profile.api_key.clone_from(&existing.api_key);
            }
        }
        let profile = validate_profile(profile)?;
        if let Some(existing) = next
            .providers
            .profiles
            .iter_mut()
            .find(|existing| existing.id == profile.id)
        {
            *existing = profile.clone();
        } else {
            next.providers.profiles.push(profile.clone());
        }
        next.providers
            .profiles
            .sort_by(|left, right| left.id.cmp(&right.id));
        if next.providers.active.trim().is_empty() || next.profile(&next.providers.active).is_none()
        {
            next.providers.active.clone_from(&profile.id);
        }
        next.save_to(&self.path)?;
        let active_changed = next.providers.active == profile.id;
        if let Ok(mut guard) = self.config.lock() {
            *guard = next;
        }
        if active_changed {
            self.rebuild_active();
            self.spawn_discovery();
        }
        Ok(self.view())
    }

    /// removes a non-active profile and persists the config.
    pub fn delete(&self, id: &str) -> Result<ProviderList, ProviderError> {
        let mut next = self
            .config
            .lock()
            .map(|guard| guard.clone())
            .map_err(|err| ProviderError::Invalid(format!("config lock is poisoned: {err}")))?;
        if next.profile(id).is_none() {
            return Err(ProviderError::Invalid(format!("no such provider: {id}")));
        }
        if next.providers.active == id {
            return Err(ProviderError::Invalid(
                "cannot delete the active provider; activate another first".to_owned(),
            ));
        }
        next.providers.profiles.retain(|profile| profile.id != id);
        next.save_to(&self.path)?;
        if let Ok(mut guard) = self.config.lock() {
            *guard = next;
        }
        Ok(self.view())
    }

    /// makes `id` the active provider, persists the config, rebuilds it and starts discovery.
    pub fn activate(&self, id: &str) -> Result<ProviderList, ProviderError> {
        let mut next = self
            .config
            .lock()
            .map(|guard| guard.clone())
            .map_err(|err| ProviderError::Invalid(format!("config lock is poisoned: {err}")))?;
        if next.profile(id).is_none() {
            return Err(ProviderError::Invalid(format!("no such provider: {id}")));
        }
        next.providers.active = id.to_owned();
        next.save_to(&self.path)?;
        if let Ok(mut guard) = self.config.lock() {
            *guard = next;
        }
        self.rebuild_active();
        self.spawn_discovery();
        Ok(self.view())
    }

    /// discovers models once and stores them in the shared catalog. returns how many were
    /// found; the pinned model stays first when the endpoint lists it.
    pub async fn discover(&self) -> Result<usize, LlmError> {
        let provider = self
            .current
            .read()
            .map(|guard| Arc::clone(&*guard))
            .map_err(|err| LlmError::Config(format!("provider lock is poisoned: {err}")))?;
        let pinned = self
            .config
            .lock()
            .ok()
            .and_then(|config| config.active_profile().map(|profile| profile.model.clone()))
            .unwrap_or_default();
        discover_models(&provider, &pinned, &self.models).await
    }

    /// starts a background discovery when running inside a tokio runtime.
    pub fn spawn_discovery(&self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let provider = self.current.read().ok().map(|guard| Arc::clone(&*guard));
            let pinned = self
                .config
                .lock()
                .ok()
                .and_then(|config| config.active_profile().map(|profile| profile.model.clone()))
                .unwrap_or_default();
            let models = Arc::clone(&self.models);
            handle.spawn(async move {
                let Some(provider) = provider else {
                    return;
                };
                let result = discover_models(&provider, &pinned, &models).await;
                if let Err(err) = result {
                    tracing::debug!(%err, "provider model discovery failed");
                }
            });
        }
    }

    #[expect(
        clippy::option_if_let_else,
        reason = "the missing-profile branch builds a different unavailable state than a failed build"
    )]
    fn rebuild_active(&self) {
        let profile = self
            .config
            .lock()
            .ok()
            .and_then(|config| config.active_profile().cloned());
        let (current, error, seeded) = match profile {
            Some(profile) => match RigProvider::from_profile(&profile, self.http_timeout) {
                Ok(provider) => {
                    let seeded = seed_models(&profile);
                    (Arc::new(provider) as Arc<dyn Provider>, None, seeded)
                }
                Err(err) => (
                    Arc::new(UnavailableProvider {
                        reason: err.to_string(),
                    }) as Arc<dyn Provider>,
                    Some(err.to_string()),
                    Vec::new(),
                ),
            },
            None => (
                Arc::new(UnavailableProvider {
                    reason: "no provider configured".to_owned(),
                }) as Arc<dyn Provider>,
                Some("no provider configured".to_owned()),
                Vec::new(),
            ),
        };
        if let Ok(mut guard) = self.current.write() {
            *guard = current;
        }
        if let Ok(mut guard) = self.active_error.lock() {
            *guard = error;
        }
        if let Ok(mut models) = self.models.lock() {
            *models = seeded;
        }
    }
}

impl Provider for ProviderRegistry {
    fn model(
        &self,
        model: &str,
    ) -> Result<rig_core::DynModel<rig_core::operation::Completion>, LlmError> {
        let provider = self
            .current
            .read()
            .map_err(|err| LlmError::Config(format!("provider lock is poisoned: {err}")))?;
        provider.model(model)
    }

    fn list_models(&self) -> ModelsFuture<'_> {
        let provider = self.current.read().ok().map(|guard| Arc::clone(&*guard));
        Box::pin(async move {
            match provider {
                Some(provider) => provider.list_models().await,
                None => Err(LlmError::Config("provider lock is poisoned".to_owned())),
            }
        })
    }
}

/// validates and normalises a profile before it is stored.
fn validate_profile(mut profile: ProviderProfile) -> Result<ProviderProfile, ProviderError> {
    profile.id = profile.id.trim().to_owned();
    profile.vendor = profile.vendor.trim().to_owned();
    profile.format = profile.format.trim().to_ascii_lowercase();
    profile.model = profile.model.trim().to_owned();
    profile.base_url = profile.base_url.trim().to_owned();
    profile.api_key = profile.api_key.trim().to_owned();
    profile.route = profile.route.trim().to_ascii_lowercase();
    profile.api_version = profile.api_version.trim().to_owned();
    profile.account_id = profile.account_id.trim().to_owned();
    profile.anthropic_version = profile.anthropic_version.trim().to_owned();
    profile.anthropic_betas = profile
        .anthropic_betas
        .into_iter()
        .map(|beta| beta.trim().to_owned())
        .filter(|beta| !beta.is_empty())
        .collect();
    if profile.id.is_empty()
        || !profile
            .id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(ProviderError::Invalid(
            "provider name must be letters, digits, dot, dash or underscore".to_owned(),
        ));
    }
    let selection = profile.selection();
    let id = rig_core::providers::registry::ProviderId::resolve(&selection)
        .map_err(|err| ProviderError::Invalid(format!("{selection}: {err}")))?;
    if !id.is_registered() {
        return Err(ProviderError::Invalid(format!(
            "{selection}: rig cannot configure this catalog-only provider"
        )));
    }
    profile.vendor = id.vendor().to_owned();
    profile.format = id
        .format()
        .map(|format| format.as_str().to_owned())
        .unwrap_or_default();
    if !profile.base_url.is_empty() {
        let parsed = url::Url::parse(&profile.base_url)
            .map_err(|err| ProviderError::Invalid(format!("base url: {err}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(ProviderError::Invalid(
                "base url must use http or https".to_owned(),
            ));
        }
    }
    if !profile.route.is_empty() && !matches!(profile.route.as_str(), "chat" | "responses") {
        return Err(ProviderError::Invalid(
            "route must be empty, chat or responses".to_owned(),
        ));
    }
    Ok(profile)
}

/// the model list the daemon starts with: the pinned model alone, when one is set.
fn seed_models(profile: &ProviderProfile) -> Vec<ModelInfo> {
    let model = profile.model.trim();
    if model.is_empty() {
        return Vec::new();
    }
    let id = rig_core::providers::registry::ProviderId::resolve(&profile.selection()).ok();
    let context_limit = id
        .and_then(|id| {
            rig_core::catalog::Catalog::builtin()
                .get(id, model)
                .and_then(|resolved| resolved.spec.context_window)
        })
        .map(u64::from);
    vec![ModelInfo {
        id: model.to_owned(),
        context_limit,
        effort_levels: effort_levels(),
        default_effort: Some(DEFAULT_EFFORT_LEVEL.to_owned()),
    }]
}

/// asks the provider for its models and writes them into the shared catalog.
async fn discover_models(
    provider: &Arc<dyn Provider>,
    pinned: &str,
    models: &Arc<Mutex<Vec<ModelInfo>>>,
) -> Result<usize, LlmError> {
    let found = provider.list_models().await?;
    if found.is_empty() {
        return Ok(0);
    }
    let ordered = order_models(found, pinned);
    if let Ok(mut guard) = models.lock() {
        *guard = ordered.clone();
    }
    Ok(ordered.len())
}

/// puts the pinned model first and normalises the fixed effort ladder onto every row.
fn order_models(mut found: Vec<ModelInfo>, pinned: &str) -> Vec<ModelInfo> {
    let pinned = pinned.trim();
    if !pinned.is_empty() {
        if let Some(at) = found.iter().position(|model| model.id == pinned) {
            let chosen = found.remove(at);
            found.insert(0, chosen);
        } else {
            found.insert(0, ModelInfo::new(pinned, None, Vec::new()));
        }
    }
    let levels = effort_levels();
    let default_effort = Some(DEFAULT_EFFORT_LEVEL.to_owned());
    for model in &mut found {
        model.effort_levels.clone_from(&levels);
        model.default_effort.clone_from(&default_effort);
    }
    found
}
