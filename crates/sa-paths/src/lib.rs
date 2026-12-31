//! the locations a client and a daemon agree on.
//!
//! both sides have to name the same socket, state directory and device key without one
//! linking the other: the client must not pull the engine in to find out where to connect,
//! and the daemon must not pull a terminal in to find out where to bind.

use std::path::PathBuf;

mod config;

pub use config::{
    AppConfig, ClientConfig, ConfigError, DaemonConfig, LspConfig, PathsConfig, ProviderProfile,
    ProvidersConfig, WebConfig, CONFIG_FILE, DEFAULT_CONTEXT_LIMIT, DEFAULT_HTTP_TIMEOUT_SECS,
};

/// the socket file name inside the runtime directory.
pub const SOCKET_FILE: &str = "daemon.sock";

/// the runtime directory, from `XDG_RUNTIME_DIR`. falls back to the per-user temp directory.
#[must_use]
pub fn default_runtime_dir() -> PathBuf {
    directories::BaseDirs::new()
        .and_then(|dirs| dirs.runtime_dir().map(|dir| dir.join("stuffies-agent")))
        .unwrap_or_else(|| {
            std::env::temp_dir().join(format!(
                "stuffies-agent-{}",
                nix::unistd::geteuid().as_raw()
            ))
        })
}

/// the default socket path under the runtime directory.
#[must_use]
pub fn default_socket_path() -> PathBuf {
    default_runtime_dir().join(SOCKET_FILE)
}

/// the default state directory, `$XDG_STATE_HOME/stuffies-agent`.
///
/// never a relative path: an unset `XDG_STATE_HOME` must not drop `.sa/` into the daemon's
/// cwd, which is usually a workspace.
#[must_use]
pub fn default_state_dir() -> PathBuf {
    directories::BaseDirs::new()
        .and_then(|dirs| dirs.state_dir().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("stuffies-agent")
}

/// the default state directory. kept as a short alias for callers that use the xdg default.
#[must_use]
pub fn state_dir() -> PathBuf {
    default_state_dir()
}

/// the configuration directory, `$XDG_CONFIG_HOME/stuffies-agent`.
#[must_use]
pub fn config_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map_or_else(
            || PathBuf::from("/tmp"),
            |dirs| dirs.config_dir().to_path_buf(),
        )
        .join("stuffies-agent")
}

/// the managed configuration file path.
#[must_use]
pub fn config_path() -> PathBuf {
    config_dir().join(CONFIG_FILE)
}

/// the key store file path under the config directory.
#[must_use]
pub fn keys_path() -> PathBuf {
    config_dir().join("keys.json")
}

/// the device identity key: written by the daemon on the first tcp start, read by a client
/// that authenticates with it.
#[must_use]
pub fn identity_path() -> PathBuf {
    state_dir().join("identity.key")
}

/// the default data directory, `$XDG_DATA_HOME/stuffies-agent`.
///
/// this is where projects and their context live unless the managed config overrides it.
#[must_use]
pub fn default_data_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map_or_else(
            || PathBuf::from("/tmp"),
            |dirs| dirs.data_dir().to_path_buf(),
        )
        .join("stuffies-agent")
}

/// the default data directory. kept as a short alias for callers that use the xdg default.
#[must_use]
pub fn app_dir() -> PathBuf {
    default_data_dir()
}

/// the projects root, `<app_dir>/projects`. each project is `<group>/<name>` under it.
#[must_use]
pub fn projects_dir() -> PathBuf {
    app_dir().join("projects")
}

/// the context root, `<app_dir>/context`. global, group and project material live here.
#[must_use]
pub fn context_dir() -> PathBuf {
    app_dir().join("context")
}
