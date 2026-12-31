//! the managed configuration every client and daemon reads from
//! `$XDG_CONFIG_HOME/stuffies-agent/config.json`.
//!
//! endpoints, models, api keys, listeners, timeouts, directories and provider profiles all
//! live here. the file is written with mode 0600 because it can hold provider api keys.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

/// the configuration file's name under [`super::config_dir`].
pub const CONFIG_FILE: &str = "config.json";

/// how long a model endpoint listing or request may wait by default.
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 60;

/// the context window used when neither the endpoint nor the catalog advertises one.
pub const DEFAULT_CONTEXT_LIMIT: u64 = 32_768;

/// why a configuration file could not be loaded or saved.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConfigError {
    /// the file could not be read or written.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// the file was not valid json or did not match the configuration shape.
    #[error("config: {0}")]
    Parse(String),
}

/// the whole managed configuration.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct AppConfig {
    /// client-side connection and debug settings.
    pub client: ClientConfig,
    /// daemon-wide limits, listeners and tools that run on its host.
    pub daemon: DaemonConfig,
    /// language-server search path settings.
    pub lsp: LspConfig,
    /// optional directory overrides.
    pub paths: PathsConfig,
    /// model provider profiles and the active one.
    pub providers: ProvidersConfig,
    /// web tool settings.
    pub web: WebConfig,
}

impl AppConfig {
    /// reads the configuration from the default path. a missing file is the default config.
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(&super::config_path())
    }

    /// reads the configuration from `path`. a missing file is the default config.
    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read_to_string(path) {
            Ok(body) => serde_json::from_str(&body)
                .map_err(|err| ConfigError::Parse(format!("{}: {err}", path.display()))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(ConfigError::Io(err)),
        }
    }

    /// writes the configuration to the default path atomically.
    pub fn save(&self) -> Result<(), ConfigError> {
        self.save_to(&super::config_path())
    }

    /// writes the configuration to `path` atomically with mode 0600, creating its parent.
    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|err| ConfigError::Parse(err.to_string()))?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, format!("{body}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp, path)?;
        Ok(())
    }

    /// the data directory holding projects and context.
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        self.paths
            .data_dir
            .clone()
            .unwrap_or_else(super::default_data_dir)
    }

    /// the projects root: `<data_dir>/projects`.
    #[must_use]
    pub fn projects_dir(&self) -> PathBuf {
        self.data_dir().join("projects")
    }

    /// the context root: `<data_dir>/context`.
    #[must_use]
    pub fn context_dir(&self) -> PathBuf {
        self.data_dir().join("context")
    }

    /// the state directory holding sessions, checkpoints and device identity.
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.paths
            .state_dir
            .clone()
            .unwrap_or_else(super::default_state_dir)
    }

    /// the runtime directory holding the socket and locks.
    #[must_use]
    pub fn runtime_dir(&self) -> PathBuf {
        self.paths
            .runtime_dir
            .clone()
            .unwrap_or_else(super::default_runtime_dir)
    }

    /// the daemon's unix socket path.
    #[must_use]
    pub fn socket_path(&self) -> PathBuf {
        self.paths
            .socket_path
            .clone()
            .unwrap_or_else(|| self.runtime_dir().join(super::SOCKET_FILE))
    }

    /// the active provider profile, falling back to the first one when the named id is absent.
    #[must_use]
    pub fn active_profile(&self) -> Option<&ProviderProfile> {
        self.providers
            .profiles
            .iter()
            .find(|profile| profile.id == self.providers.active)
            .or_else(|| self.providers.profiles.first())
    }

    /// the provider profile with `id`.
    #[must_use]
    pub fn profile(&self, id: &str) -> Option<&ProviderProfile> {
        self.providers
            .profiles
            .iter()
            .find(|profile| profile.id == id)
    }
}

/// client connection settings. these belong to the client host, not the daemon.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct ClientConfig {
    /// the remote daemon address, which replaces the local socket when set.
    pub remote: Option<String>,
    /// the remote daemon's pinned public key as hex.
    pub daemon_key: Option<String>,
    /// a file that receives raw terminal key reports, when debugging the tui.
    pub keylog: Option<PathBuf>,
}

/// daemon-wide settings read once at start.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct DaemonConfig {
    /// the tcp listener address; none means unix socket only.
    pub listen: Option<SocketAddr>,
    /// the cap on output tokens per model call.
    pub max_tokens: Option<u64>,
    /// the deadline in seconds for one turn.
    pub turn_timeout_secs: u64,
    /// the deadline in seconds for one tool call.
    pub tool_timeout_secs: u64,
    /// how long an auxiliary model call may take.
    pub aux_budget_secs: u64,
    /// how long an http request to a provider may wait.
    pub http_timeout_secs: u64,
    /// the shell `/term` opens on the daemon's host.
    pub shell: String,
    /// the verification command the workspace runs, when it has one.
    pub gate_command: String,
    /// the line the gate prints when it passed.
    pub gate_ok: String,
    /// when true this daemon is a handover target: projects are only created or removed by
    /// handover from the local daemon, never directly.
    pub handover_only: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            listen: None,
            max_tokens: None,
            turn_timeout_secs: 1800,
            tool_timeout_secs: 600,
            aux_budget_secs: 20,
            http_timeout_secs: DEFAULT_HTTP_TIMEOUT_SECS,
            shell: "/bin/sh".to_owned(),
            gate_command: String::new(),
            gate_ok: "gate: ok".to_owned(),
            handover_only: false,
        }
    }
}

/// language-server discovery settings.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct LspConfig {
    /// directories searched for language-server binaries, in order. empty uses the
    /// daemon's own path, then a login shell's path, then `~/.local/bin`.
    pub search_path: Vec<PathBuf>,
}

/// optional directory overrides. absent values use the xdg defaults.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct PathsConfig {
    /// overrides `$XDG_DATA_HOME/stuffies-agent`.
    pub data_dir: Option<PathBuf>,
    /// overrides `$XDG_STATE_HOME/stuffies-agent`.
    pub state_dir: Option<PathBuf>,
    /// overrides `$XDG_RUNTIME_DIR/stuffies-agent`.
    pub runtime_dir: Option<PathBuf>,
    /// overrides the socket path under the runtime directory.
    pub socket_path: Option<PathBuf>,
}

/// web tool settings.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct WebConfig {
    /// the search endpoint `web_search` queries.
    pub search_endpoint: String,
    /// whether web fetch may reach loopback and private addresses.
    pub allow_local_fetch: bool,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            search_endpoint: "https://html.duckduckgo.com/html/".to_owned(),
            allow_local_fetch: false,
        }
    }
}

/// provider profiles and the one new turns use.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct ProvidersConfig {
    /// the id of the active profile.
    pub active: String,
    /// every configured provider profile, sorted by id.
    pub profiles: Vec<ProviderProfile>,
}

impl Default for ProvidersConfig {
    fn default() -> Self {
        Self {
            active: "default".to_owned(),
            profiles: vec![ProviderProfile::default()],
        }
    }
}

/// one configured provider: a rig provider selection, its settings and its api key.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct ProviderProfile {
    /// the profile's unique name.
    pub id: String,
    /// the rig provider vendor, e.g. `openai`, `anthropic`, `deepseek`.
    pub vendor: String,
    /// the protocol family (`openai`, `anthropic`, `gemini`), or empty to use the vendor's default.
    pub format: String,
    /// the model new sessions use on this profile.
    pub model: String,
    /// additional model ids offered by this profile, beyond the default and discovery.
    pub models: Vec<String>,
    /// the endpoint override; empty uses the provider's own base url.
    pub base_url: String,
    /// the api key, stored in the managed config file. never sent back by provider.list.
    pub api_key: String,
    /// the context window in tokens, used when the endpoint or catalog reports none.
    pub context_limit: u64,
    /// the openai-family completion route: `chat`, `responses`, or empty for the default.
    pub route: String,
    /// azure's api-version query parameter, when the provider needs one.
    pub api_version: String,
    /// the account id a gateway requires beside the key.
    pub account_id: String,
    /// the anthropic-version header override, when the provider needs one.
    pub anthropic_version: String,
    /// anthropic beta flags, each added as an `anthropic-beta` header.
    pub anthropic_betas: Vec<String>,
}

impl Default for ProviderProfile {
    fn default() -> Self {
        Self {
            id: "default".to_owned(),
            vendor: "openai".to_owned(),
            format: "openai".to_owned(),
            model: String::new(),
            models: Vec::new(),
            base_url: String::new(),
            api_key: String::new(),
            context_limit: DEFAULT_CONTEXT_LIMIT,
            route: "chat".to_owned(),
            api_version: String::new(),
            account_id: String::new(),
            anthropic_version: String::new(),
            anthropic_betas: Vec::new(),
        }
    }
}

impl ProviderProfile {
    /// the rig selection this profile names, as `vendor` or `vendor/format`.
    #[must_use]
    pub fn selection(&self) -> String {
        if self.format.trim().is_empty() {
            self.vendor.trim().to_owned()
        } else {
            format!("{}/{}", self.vendor.trim(), self.format.trim())
        }
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;

    #[test]
    fn a_missing_file_is_the_default_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = AppConfig::load_from(&dir.path().join("absent.json")).expect("load");
        assert_eq!(config.providers.active, "default");
        let profile = config.active_profile().expect("default profile");
        assert_eq!(profile.vendor, "openai");
        assert_eq!(profile.format, "openai");
        assert_eq!(profile.route, "chat");
        assert_eq!(profile.context_limit, 32_768);
        assert!(!config.web.allow_local_fetch);
    }

    #[test]
    fn a_config_round_trips_with_profiles_and_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested/config.json");
        let mut config = AppConfig::default();
        config.paths.data_dir = Some(dir.path().join("data"));
        config.paths.state_dir = Some(dir.path().join("state"));
        config.paths.runtime_dir = Some(dir.path().join("run"));
        config.paths.socket_path = Some(dir.path().join("run/custom.sock"));
        config.client.remote = Some("example:7677".to_owned());
        config.daemon.listen = Some("127.0.0.1:7677".parse().expect("addr"));
        config.daemon.turn_timeout_secs = 99;
        config.web.search_endpoint = "https://search.example/".to_owned();
        let profile = ProviderProfile {
            id: "clankers".to_owned(),
            base_url: "https://clankers.example/v1".to_owned(),
            model: "deepseek".to_owned(),
            models: vec!["deepseek-reasoner".to_owned(), "deepseek-chat".to_owned()],
            api_key: "sk-clankers".to_owned(),
            context_limit: 65_536,
            route: "responses".to_owned(),
            anthropic_betas: vec!["beta-a".to_owned()],
            ..ProviderProfile::default()
        };
        config.providers.active = "clankers".to_owned();
        config.providers.profiles.push(profile);

        config.save_to(&path).expect("save");
        let loaded = AppConfig::load_from(&path).expect("load");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "a config that holds api keys is private");
        }
        assert_eq!(loaded.projects_dir(), dir.path().join("data/projects"));
        assert_eq!(loaded.context_dir(), dir.path().join("data/context"));
        assert_eq!(loaded.state_dir(), dir.path().join("state"));
        assert_eq!(loaded.runtime_dir(), dir.path().join("run"));
        assert_eq!(loaded.socket_path(), dir.path().join("run/custom.sock"));
        assert_eq!(loaded.client.remote.as_deref(), Some("example:7677"));
        assert_eq!(
            loaded.daemon.listen,
            Some("127.0.0.1:7677".parse().expect("addr"))
        );
        assert_eq!(loaded.daemon.turn_timeout_secs, 99);
        assert_eq!(loaded.web.search_endpoint, "https://search.example/");
        let profile = loaded.active_profile().expect("active");
        assert_eq!(profile.id, "clankers");
        assert_eq!(profile.api_key, "sk-clankers");
        assert_eq!(profile.models, ["deepseek-reasoner", "deepseek-chat"]);
        assert_eq!(profile.context_limit, 65_536);
        assert_eq!(profile.route, "responses");
        assert_eq!(profile.anthropic_betas, ["beta-a"]);
    }

    #[test]
    fn absent_path_overrides_use_the_xdg_defaults() {
        let config = AppConfig::default();
        assert!(config.data_dir().is_absolute());
        assert!(config.state_dir().is_absolute());
        assert!(config.runtime_dir().is_absolute());
        assert_eq!(
            config.socket_path(),
            config.runtime_dir().join(super::super::SOCKET_FILE)
        );
        assert_eq!(config.projects_dir(), config.data_dir().join("projects"));
        assert_eq!(config.context_dir(), config.data_dir().join("context"));
    }
}
