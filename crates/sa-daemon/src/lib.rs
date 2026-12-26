//! unix socket and encrypted tcp servers, dispatcher host and supervision.

pub mod conn;
pub mod socket;
pub mod tcp;

use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sa_core::dispatcher::Dispatcher;
use sa_core::llm::Provider;
use sa_core::manager::{Manager, ManagerConfig};
use sa_core::peer;
use sa_core::store::Store;
use sa_proto::error::{code, RpcError};
use tokio::net::UnixStream;

/// what the daemon needs to start: where it binds, stores and how it calls the model.
#[derive(Debug, Clone)]
pub struct Config {
    /// the directory holding the socket, `$XDG_RUNTIME_DIR/stuffies-agent`.
    pub runtime_dir: PathBuf,
    /// the socket path, `SA_SOCKET` overriding it.
    pub socket_path: PathBuf,
    /// the state directory, `$XDG_STATE_HOME/stuffies-agent`.
    pub state_dir: PathBuf,
    /// the sqlite database path under the state directory.
    pub db_path: PathBuf,
    /// the model turns run on by default.
    pub model: String,
    /// a stable fingerprint of this host, for owner fencing.
    pub host_fingerprint: String,
    /// the deadline in seconds for one turn.
    pub turn_timeout_secs: u64,
    /// the deadline in seconds for one tool call, `SA_TOOL_TIMEOUT`. a call that runs past
    /// it is stopped and the timeout returned to the model, so the turn carries on.
    pub tool_timeout_secs: u64,
    /// the deadline in seconds for an auxiliary model call.
    pub aux_budget_secs: u64,
    /// the tcp address the encrypted listener binds, `SA_LISTEN`. none means unix socket only.
    pub listen: Option<SocketAddr>,
    /// this daemon's device identity key.
    pub identity_path: PathBuf,
    /// the device keys admitted over tcp, one hex public key per line.
    pub allowlist_path: PathBuf,
}

impl Config {
    /// the daemon-wide store. sessions record their own `cwd`. nothing is written into a
    /// workspace: per-workspace config lives under `$XDG_CONFIG_HOME/sa/workspaces/`.
    #[must_use]
    pub fn from_env() -> Self {
        let runtime_dir = socket::default_runtime_dir();
        // never a relative path: an unset XDG_STATE_HOME must not drop `.sa/` into the
        // daemon's cwd, which is usually a workspace.
        let state_dir = state_dir();
        let socket_path = std::env::var_os("SA_SOCKET")
            .map_or_else(|| runtime_dir.join(socket::SOCKET_FILE), PathBuf::from);
        Self {
            db_path: state_dir.join("sa.db"),
            model: std::env::var("SA_MODEL").unwrap_or_default(),
            host_fingerprint: host_fingerprint(&state_dir),
            turn_timeout_secs: std::env::var("SA_TURN_TIMEOUT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1800),
            tool_timeout_secs: std::env::var("SA_TOOL_TIMEOUT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(600),
            aux_budget_secs: std::env::var("SA_AUX_BUDGET")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(20),
            runtime_dir,
            socket_path,
            state_dir,
            listen: std::env::var("SA_LISTEN").ok().and_then(|v| v.parse().ok()),
            identity_path: identity_path(),
            allowlist_path: allowlist_path(),
        }
    }

    /// a config rooted entirely at `root`, for tests.
    #[must_use]
    pub fn at(root: &Path) -> Self {
        let state_dir = root.join("state");
        Self {
            runtime_dir: root.join("run"),
            socket_path: root.join("run").join(socket::SOCKET_FILE),
            db_path: state_dir.join("sa.db"),
            model: String::new(),
            host_fingerprint: "test-host".to_owned(),
            turn_timeout_secs: 1800,
            tool_timeout_secs: 600,
            aux_budget_secs: 20,
            listen: None,
            identity_path: root.join("state").join("identity.key"),
            allowlist_path: root.join("config").join("authorized_devices"),
            state_dir,
        }
    }
}

/// the daemon's state directory: the session store, the effort cache and the client log.
///
/// never a relative path: an unset `XDG_STATE_HOME` must not drop state into whatever
/// directory the process was started in, which is usually a workspace.
/// `SA_STATE_DIR` overrides it, which is what lets a second daemon run beside the first.
#[must_use]
pub fn state_dir() -> PathBuf {
    std::env::var_os("SA_STATE_DIR").map_or_else(
        || {
            directories::BaseDirs::new()
                .and_then(|dirs| dirs.state_dir().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join("stuffies-agent")
        },
        PathBuf::from,
    )
}

/// the device identity key: written by the daemon on the first tcp start, read by a client
/// that authenticates with it.
#[must_use]
pub fn identity_path() -> PathBuf {
    state_dir().join("identity.key")
}

/// the device keys a daemon admits over tcp, one hex public key per line.
#[must_use]
pub fn allowlist_path() -> PathBuf {
    sa_core::workspace::config_dir().join("authorized_devices")
}

/// stable local identifier, never a hostname or address.
///
/// reads `/etc/machine-id`, then the machine-id kept in the state directory. a host with
/// neither gets an identifier for this process and nothing is written: the state directory
/// is not this function's to create. the daemon persists one itself so a restart keeps the
/// same value.
#[must_use]
pub fn host_fingerprint(state_dir: &Path) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    if let Ok(machine) = std::fs::read("/etc/machine-id") {
        hasher.update(&machine);
    } else if let Ok(stored) = std::fs::read_to_string(state_dir.join("machine-id")) {
        hasher.update(stored.trim().as_bytes());
    } else {
        hasher.update(uuid::Uuid::new_v4().to_string().as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// the daemon's fingerprint: the same identifier, with a machine-id kept in the state
/// directory when the host has none, so a restart is the same owner.
fn own_fingerprint(state_dir: &Path) -> std::io::Result<String> {
    if std::fs::read("/etc/machine-id").is_err() && !state_dir.join("machine-id").exists() {
        std::fs::create_dir_all(state_dir)?;
        std::fs::write(
            state_dir.join("machine-id"),
            uuid::Uuid::new_v4().to_string(),
        )?;
    }
    Ok(host_fingerprint(state_dir))
}

/// the workspace gate, when the operator names one.
///
/// `SA_GATE_COMMAND` is the check to run, `SA_GATE_OK` the line it prints when it passed.
/// unset means this deployment has no gate, which is the honest answer for a daemon serving
/// repositories whose verification command it does not know.
fn gate_from_env() -> Option<sa_core::manager::Gate> {
    let command = std::env::var("SA_GATE_COMMAND").ok()?;
    let command = command.trim().to_owned();
    if command.is_empty() {
        return None;
    }
    Some(sa_core::manager::Gate {
        command,
        ok_line: std::env::var("SA_GATE_OK").unwrap_or_else(|_| "gate: ok".to_owned()),
    })
}

/// why the daemon could not start or serve.
#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    /// the socket or a state path could not be opened.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// the store could not be opened.
    #[error("store: {0}")]
    Store(#[from] sa_core::store::StoreError),
    /// the manager refused the operation.
    #[error("manager: {0}")]
    Manager(#[from] sa_core::manager::ManagerError),
}

/// everything a daemon needs before it accepts a connection.
struct Host {
    dispatcher: Arc<Dispatcher>,
    manager: Arc<Manager>,
}

/// builds the model catalog, the mcp servers, the language servers and the manager.
///
/// `store` is where sessions live. the socket daemon opens the database in the state
/// directory; a standalone run passes an in-memory one, so nothing it does can reach the
/// daemon's rows.
///
/// `scratch` is where checkpoints and spilled tool output go. `None` is the daemon, which
/// keeps them in the state directory it owns; a path is a run that outlives nothing, and
/// then the state directory is only read: what it learns there is not written back and
/// nothing new is created in it.
async fn host(
    cfg: &Config,
    provider: Arc<dyn Provider>,
    store: Store,
    scratch: Option<&Path>,
) -> Result<Host, DaemonError> {
    if scratch.is_none() {
        std::fs::create_dir_all(&cfg.state_dir)?;
    }
    let scratch_dir = scratch.unwrap_or(&cfg.state_dir).to_path_buf();

    // ask the endpoint what it serves rather than inventing a name. if it cannot answer
    // yet, keep asking in the background: the bar simply omits the area until it can.
    let mut discovered = Vec::new();
    if cfg.model.trim().is_empty() {
        for attempt in 1..=3 {
            match provider.list_models().await {
                Ok(models) if !models.is_empty() => {
                    tracing::info!(
                        models = models.len(),
                        model = %models[0].id,
                        context_limit = ?models[0].context_limit,
                        "resolved models from the endpoint"
                    );
                    discovered = models;
                    break;
                }
                Ok(_) => tracing::debug!(attempt, "endpoint reported no models"),
                Err(err) => tracing::debug!(attempt, %err, "model discovery failed"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    } else {
        // a pinned model is the default, not the whole catalog: the endpoint's other models
        // stay selectable. keep the pin first and, when the endpoint does not list it, keep
        // it as the only known entry rather than inventing a window for it.
        let pinned = cfg.model.clone();
        let catalog = provider.list_models().await.unwrap_or_default();
        if catalog.is_empty() {
            discovered.push(sa_core::llm::ModelInfo {
                id: pinned,
                context_limit: None,
                effort_levels: Vec::new(),
                default_effort: None,
            });
        } else {
            let at = catalog
                .iter()
                .position(|model| model.id == pinned)
                .unwrap_or(0);
            let mut ordered = catalog;
            if ordered[at].id == pinned {
                let chosen = ordered.remove(at);
                ordered.insert(0, chosen);
            } else {
                ordered.insert(
                    0,
                    sa_core::llm::ModelInfo {
                        id: pinned,
                        context_limit: None,
                        effort_levels: Vec::new(),
                        default_effort: None,
                    },
                );
            }
            discovered = ordered;
        }
    }

    // effort levels are probed once and then remembered, so a restart costs no requests.
    // a run that keeps nothing still reads what a daemon learned and writes nothing back.
    let efforts = cfg.state_dir.join("efforts.json");
    let cache = if scratch.is_none() {
        sa_core::llm::EffortCache::new(efforts)
    } else {
        sa_core::llm::EffortCache::read_only(efforts)
    };
    // the endpoint the provider actually speaks to, not the one the environment names: they
    // can differ, and a key from the wrong one caches one server's levels under another's.
    let endpoint = provider.endpoint();
    for model in &mut discovered {
        if model.effort_levels.is_empty() {
            if let Some(found) = cache.get(&endpoint, &model.id) {
                tracing::info!(
                    model = %model.id,
                    levels = ?found.levels,
                    default = ?found.default,
                    "effort levels from cache"
                );
                model.effort_levels = found.levels;
                model.default_effort = found.default;
            }
        }
    }

    let models: Arc<std::sync::Mutex<Vec<sa_core::llm::ModelInfo>>> =
        Arc::new(std::sync::Mutex::new(discovered));

    // a server that publishes no effort levels is asked which ones it honours, once, in the
    // background: one request per candidate is too slow to hold startup behind.
    {
        let slot = Arc::clone(&models);
        let prober = Arc::clone(&provider);
        tokio::spawn(async move {
            let targets: Vec<String> = slot
                .lock()
                .map(|models| {
                    models
                        .iter()
                        .filter(|model| model.effort_levels.is_empty())
                        .map(|model| model.id.clone())
                        .collect()
                })
                .unwrap_or_default();
            for id in targets {
                let found = prober.probe_efforts(&id).await;
                if found.levels.is_empty() {
                    continue;
                }
                tracing::info!(
                    model = %id,
                    levels = ?found.levels,
                    default = ?found.default,
                    "probed the effort levels"
                );
                if let Ok(mut models) = slot.lock() {
                    if let Some(model) = models.iter_mut().find(|model| model.id == id) {
                        model.effort_levels = found.levels.clone();
                        model.default_effort = found.default.clone();
                    }
                }
                cache.remember(&endpoint, &id, &found);
            }
        });
    }
    if models.lock().map_or(true, |m| m.is_empty()) {
        let slot = Arc::clone(&models);
        let provider = Arc::clone(&provider);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                if let Ok(found) = provider.list_models().await {
                    if let Some(first) = found.first() {
                        tracing::info!(
                            model = %first.id,
                            context_limit = ?first.context_limit,
                            "resolved model from the endpoint"
                        );
                        if let Ok(mut guard) = slot.lock() {
                            *guard = found;
                        }
                        return;
                    }
                }
            }
        });
    }

    // mcp servers are reached once, for the daemon's lifetime, so a turn never pays for a
    // server start. a server that fails is reported and the rest still work.
    let mcp_config = sa_core::mcp::Config::load_default();
    let mcp = Arc::new(sa_core::mcp::Hub::connect(&mcp_config).await);
    for server in mcp.status() {
        if let Some(error) = server.error {
            tracing::warn!(server = %server.name, %error, "mcp server unavailable");
        } else {
            tracing::info!(
                server = %server.name,
                tools = server.tools.len(),
                "mcp server connected"
            );
        }
    }

    // language servers start when a turn first asks about a file they cover, so a daemon
    // that never touches a project pays nothing for them.
    let lsp = Arc::new(sa_core::lsp::Hub::new());

    let manager = Arc::new(Manager::new(
        store,
        Arc::new(ManagerConfig {
            host_fingerprint: cfg.host_fingerprint.clone(),
            provider,
            max_tokens: std::env::var("SA_MAX_TOKENS")
                .ok()
                .and_then(|v| v.parse().ok()),
            models,
            mcp,
            lsp,
            gate: gate_from_env(),
            lock_dir: cfg.runtime_dir.join("locks"),
            checkpoint_dir: scratch_dir.join("checkpoints"),
            spill_dir: scratch_dir.join("spill"),
            turn_timeout_secs: cfg.turn_timeout_secs,
            tool_timeout_secs: cfg.tool_timeout_secs,
            aux_budget_secs: cfg.aux_budget_secs,
        }),
    ));

    // a checkpoint nothing will restore is a leak. expire them at startup rather than on a
    // timer: a daemon that is not running has nothing to expire on behalf of.
    let expired = sa_core::workspace::expire_checkpoints(
        &scratch_dir.join("checkpoints"),
        sa_core::workspace::CHECKPOINT_MAX_AGE,
    );
    if expired > 0 {
        tracing::info!(expired, "expired checkpoints past their age");
    }

    let recovered = manager.recover()?;
    if recovered > 0 {
        tracing::warn!(recovered, "turns interrupted by the previous daemon");
    }

    let dispatcher = Arc::new(Dispatcher::new(Arc::clone(&manager)));
    Ok(Host {
        dispatcher,
        manager,
    })
}

/// runs the daemon's machinery inside this process and returns the client end of a
/// socketpair wired to it.
///
/// nothing is bound: no socket file, no port, no listener. a daemon already running on this
/// machine is never contacted and never disturbed, and because the store is in memory the
/// run leaves no session behind. it is the supported way to use `sa` without a daemon
/// running, and it is read-only for the state directory: what it needs to write as it goes
/// — checkpoints and spilled output — lives in a temporary directory removed with the
/// connection.
pub async fn standalone(
    cfg: Config,
    provider: Arc<dyn Provider>,
) -> Result<UnixStream, DaemonError> {
    let scratch = Scratch::new()?;
    let host = host(&cfg, provider, Store::open_in_memory()?, Some(&scratch.dir)).await?;
    let (backend, client) = UnixStream::pair()?;
    tokio::spawn(async move {
        if let Err(err) = conn::serve(backend, host.dispatcher, host.manager).await {
            tracing::debug!(%err, "standalone connection closed");
        }
        // the scratch directory is removed with the connection it belonged to.
        drop(scratch);
    });
    Ok(client)
}

/// a run's own scratch directory, removed when the run ends.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("stuffies-agent-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// runs the daemon until `shutdown` resolves.
pub async fn run(
    mut cfg: Config,
    provider: Arc<dyn Provider>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), DaemonError> {
    socket::prepare_runtime_dir(&cfg.runtime_dir)?;
    cfg.host_fingerprint = own_fingerprint(&cfg.state_dir)?;
    let store = Store::open(&cfg.db_path)?;
    let Host {
        dispatcher,
        manager,
    } = host(&cfg, provider, store, None).await?;

    let listener = socket::bind(&cfg.socket_path)?;
    let remote = cfg
        .listen
        .map(|addr| tcp::bind(addr, &cfg.identity_path, &cfg.allowlist_path))
        .transpose()?;
    let own_uid = nix::unistd::geteuid().as_raw();

    tracing::info!(
        socket = %cfg.socket_path.display(),
        model = %manager.default_model(),
        effort = ?manager.default_effort_for(&manager.default_model()),
        context_limit = ?manager.context_limit(&manager.default_model()),
        "sa daemon listening"
    );
    if let Some(remote) = &remote {
        tracing::info!(
            addr = %remote.local_addr()?,
            key = %remote.public_hex(),
            "sa daemon listening on tcp"
        );
    }

    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            accepted = tcp_accept(remote.as_ref(), &dispatcher, &manager), if remote.is_some() => {
                accepted?;
            }
            accepted = listener.accept() => {
                let (stream, _addr) = accepted?;
                let std_stream = stream.into_std()?;
                let uid = conn::peer_uid(&std_stream)?;
                std_stream.set_nonblocking(true)?;
                let stream = tokio::net::UnixStream::from_std(std_stream)?;

                if let Err(err) = peer::check_uid(own_uid, uid) {
                    let error = RpcError::new(code::PEER_UID_MISMATCH, err.to_string());
                    tokio::spawn(async move {
                        let _ = conn::reject(stream, error).await;
                    });
                    continue;
                }

                let dispatcher = Arc::clone(&dispatcher);
                let manager = Arc::clone(&manager);
                tokio::spawn(async move {
                    if let Err(err) = conn::serve(stream, dispatcher, manager).await {
                        tracing::debug!(%err, "connection closed");
                    }
                });
            }
        }
    }

    let _ = std::fs::remove_file(&cfg.socket_path);
    tracing::info!("sa daemon stopped");
    Ok(())
}

/// accepts one encrypted connection, or waits for ever when no tcp listener is configured.
async fn tcp_accept(
    remote: Option<&tcp::Listener>,
    dispatcher: &Arc<Dispatcher>,
    manager: &Arc<Manager>,
) -> std::io::Result<SocketAddr> {
    match remote {
        Some(remote) => {
            remote
                .accept(Arc::clone(dispatcher), Arc::clone(manager))
                .await
        }
        None => std::future::pending().await,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// a standalone run's scratch directory is removed with the run that made it.
    #[test]
    fn a_scratch_directory_is_removed_when_the_run_ends() {
        let path = {
            let scratch = Scratch::new().expect("scratch");
            assert!(scratch.dir.is_dir(), "the scratch directory is created");
            scratch.dir.clone()
        };
        assert!(!path.exists(), "the scratch directory outlived the run");
    }
}
