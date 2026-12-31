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
use sa_core::providers::ProviderRegistry;
use sa_core::store::Store;
use sa_proto::error::{code, RpcError};

/// what the daemon needs to start: where it binds, stores and how it calls the model.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    /// the directory holding the socket, `$XDG_RUNTIME_DIR/stuffies-agent`.
    pub runtime_dir: PathBuf,
    /// the socket path from the managed config, or the runtime directory's default.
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
    /// the deadline in seconds for one tool call. a call that runs past it is stopped and
    /// the timeout returned to the model, so the turn carries on.
    pub tool_timeout_secs: u64,
    /// the deadline in seconds for an auxiliary model call.
    pub aux_budget_secs: u64,
    /// the tcp address the encrypted listener binds. none means unix socket only.
    pub listen: Option<SocketAddr>,
    /// this daemon's device identity key.
    pub identity_path: PathBuf,
    /// the device keys admitted over tcp, one hex public key per line.
    pub allowlist_path: PathBuf,
    /// the root every project and session lives under.
    pub projects_dir: PathBuf,
    /// the root context and skills are read from.
    pub context_dir: PathBuf,
    /// the cap on output tokens per model call.
    pub max_tokens: Option<u64>,
    /// the endpoint `web_search` queries.
    pub web_search_endpoint: String,
    /// whether web fetch may reach loopback and private addresses.
    pub web_allow_local_fetch: bool,
    /// the shell `/term` opens.
    pub shell: String,
    /// the workspace verification gate, when configured.
    pub gate: Option<sa_core::manager::Gate>,
    /// how long an http request to a provider may wait.
    pub http_timeout_secs: u64,
    /// managed config and its file path, when the daemon owns the provider registry.
    pub provider_config: Option<(sa_paths::AppConfig, PathBuf)>,
    /// the managed key store file.
    pub keys_path: PathBuf,
    /// where private keys are materialised for git commands.
    pub key_dir: PathBuf,
    /// where per-project handover locks live.
    pub handover_dir: PathBuf,
    /// where temporary project transfer archives live.
    pub transfer_dir: PathBuf,
    /// the remote daemon a local daemon may hand projects to.
    pub remote: Option<sa_core::manager::RemoteEndpoint>,
    /// this node is a handover target: direct project create/clone/delete is refused.
    pub handover_only: bool,
}

impl Config {
    /// the config a daemon loads from the managed file, keeping the file path so the
    /// provider manager can write profile changes back to it.
    #[must_use]
    pub fn from_app(config: sa_paths::AppConfig, path: PathBuf) -> Self {
        let runtime_dir = config.runtime_dir();
        let key_dir = runtime_dir.join("keys");
        let state_dir = config.state_dir();
        let daemon = &config.daemon;
        let remote = config
            .client
            .remote
            .as_deref()
            .filter(|addr| !addr.trim().is_empty())
            .zip(
                config
                    .client
                    .daemon_key
                    .as_deref()
                    .filter(|key| !key.trim().is_empty()),
            )
            .map(|(addr, key)| sa_core::manager::RemoteEndpoint::new(addr.trim(), key.trim()));
        let handover_dir = state_dir.join("handover");
        let transfer_dir = state_dir.join("transfers");
        let gate = (!daemon.gate_command.trim().is_empty()).then(|| {
            sa_core::manager::Gate::new(daemon.gate_command.trim(), daemon.gate_ok.trim())
        });
        Self {
            db_path: state_dir.join("sa.db"),
            model: config
                .active_profile()
                .map(|profile| profile.model.clone())
                .unwrap_or_default(),
            host_fingerprint: host_fingerprint(&state_dir),
            turn_timeout_secs: daemon.turn_timeout_secs,
            tool_timeout_secs: daemon.tool_timeout_secs,
            aux_budget_secs: daemon.aux_budget_secs,
            runtime_dir,
            socket_path: config.socket_path(),
            state_dir: config.state_dir(),
            listen: daemon.listen,
            identity_path: config.state_dir().join("identity.key"),
            allowlist_path: sa_paths::config_dir().join("authorized_devices"),
            projects_dir: config.projects_dir(),
            context_dir: config.context_dir(),
            max_tokens: daemon.max_tokens,
            web_search_endpoint: config.web.search_endpoint.clone(),
            web_allow_local_fetch: config.web.allow_local_fetch,
            shell: daemon.shell.clone(),
            gate,
            http_timeout_secs: daemon.http_timeout_secs.max(1),
            key_dir,
            keys_path: sa_paths::keys_path(),
            handover_dir,
            transfer_dir,
            remote,
            handover_only: daemon.handover_only,
            provider_config: Some((config, path)),
        }
    }

    /// a config rooted entirely at `root`, for tests.
    #[must_use]
    pub fn at(root: &Path) -> Self {
        let state_dir = root.join("state");
        Self {
            runtime_dir: root.join("run"),
            socket_path: root.join("run").join(sa_paths::SOCKET_FILE),
            db_path: state_dir.join("sa.db"),
            model: String::new(),
            host_fingerprint: "test-host".to_owned(),
            turn_timeout_secs: 1800,
            tool_timeout_secs: 600,
            aux_budget_secs: 20,
            listen: None,
            identity_path: root.join("state").join("identity.key"),
            allowlist_path: root.join("config").join("authorized_devices"),
            // tests work in their own temp directories rather than under the real projects
            // root; the scenarios that check confinement set a root of their own.
            projects_dir: PathBuf::from("/"),
            context_dir: root.join("context"),
            state_dir,
            max_tokens: None,
            web_search_endpoint: sa_paths::WebConfig::default().search_endpoint,
            web_allow_local_fetch: false,
            shell: sa_paths::DaemonConfig::default().shell,
            gate: None,
            http_timeout_secs: sa_paths::DEFAULT_HTTP_TIMEOUT_SECS,
            provider_config: None,
            keys_path: root.join("config").join("keys.json"),
            key_dir: root.join("run").join("keys"),
            handover_dir: root.join("state").join("handover"),
            transfer_dir: root.join("state").join("transfers"),
            remote: None,
            handover_only: false,
        }
    }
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
        write!(out, "{byte:02x}").unwrap_or(());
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

/// why the daemon could not start or serve.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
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
    /// the managed configuration was invalid.
    #[error("config: {0}")]
    Config(String),
}

/// everything a daemon needs before it accepts a connection.
struct Host {
    dispatcher: Arc<Dispatcher>,
    manager: Arc<Manager>,
}

/// the provider the daemon runs turns on, its shared model catalog and the registry when the
/// managed config owns it.
async fn provider_state(
    cfg: &Config,
    explicit: Option<Arc<dyn Provider>>,
) -> Result<
    (
        Arc<dyn Provider>,
        Arc<std::sync::Mutex<Vec<sa_core::llm::ModelInfo>>>,
        Option<Arc<ProviderRegistry>>,
    ),
    DaemonError,
> {
    if let Some((app_config, config_path)) = &cfg.provider_config {
        let registry = Arc::new(ProviderRegistry::new(
            app_config.clone(),
            config_path.clone(),
            std::time::Duration::from_secs(cfg.http_timeout_secs.max(1)),
        ));
        let models = registry.models();
        startup_discovery(&registry, &models).await;
        let provider = Arc::clone(&registry) as Arc<dyn Provider>;
        return Ok((provider, models, Some(registry)));
    }
    let provider = explicit.ok_or_else(|| {
        DaemonError::Config("no provider supplied and no managed config loaded".to_owned())
    })?;
    let (provider, models) = legacy_provider_state(cfg, provider).await;
    Ok((provider, models, None))
}

/// discovers the managed provider's model catalog at start: three blocking attempts when the
/// catalog is empty, then a background retry; a pinned model seeds the catalog and discovery
/// refreshes it in the background.
async fn startup_discovery(
    registry: &Arc<ProviderRegistry>,
    models: &Arc<std::sync::Mutex<Vec<sa_core::llm::ModelInfo>>>,
) {
    let empty = models.lock().map_or(true, |found| found.is_empty());
    if !empty {
        registry.spawn_discovery();
        return;
    }
    for attempt in 1..=3 {
        match registry.discover().await {
            Ok(count) if count > 0 => break,
            Ok(_) => tracing::debug!(attempt, "provider reported no models"),
            Err(err) => tracing::debug!(attempt, %err, "provider discovery failed"),
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    if models.lock().map_or(true, |found| found.is_empty()) {
        let registry = Arc::clone(registry);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await;
                if registry.discover().await.unwrap_or(0) > 0 {
                    return;
                }
            }
        });
    }
}

/// the explicit provider a scenario or test hands the daemon, with its catalog kept in step.
async fn legacy_provider_state(
    cfg: &Config,
    provider: Arc<dyn Provider>,
) -> (
    Arc<dyn Provider>,
    Arc<std::sync::Mutex<Vec<sa_core::llm::ModelInfo>>>,
) {
    let mut discovered = legacy_discover(cfg, &provider).await;
    let levels = sa_core::llm::effort_levels();
    let default_effort = Some(sa_core::llm::DEFAULT_EFFORT_LEVEL.to_owned());
    for model in &mut discovered {
        model.effort_levels.clone_from(&levels);
        model.default_effort.clone_from(&default_effort);
    }
    let models: Arc<std::sync::Mutex<Vec<sa_core::llm::ModelInfo>>> =
        Arc::new(std::sync::Mutex::new(discovered));
    if models.lock().map_or(true, |found| found.is_empty()) {
        spawn_legacy_discovery(provider.clone(), models.clone());
    }
    (provider, models)
}

/// the explicit provider's model list at startup, with the pinned model first.
async fn legacy_discover(
    cfg: &Config,
    provider: &Arc<dyn Provider>,
) -> Vec<sa_core::llm::ModelInfo> {
    if cfg.model.trim().is_empty() {
        for attempt in 1..=3 {
            match provider.list_models().await {
                Ok(models) if !models.is_empty() => return models,
                Ok(_) => tracing::debug!(attempt, "endpoint reported no models"),
                Err(err) => tracing::debug!(attempt, %err, "model discovery failed"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        return Vec::new();
    }
    let pinned = cfg.model.clone();
    let catalog = provider.list_models().await.unwrap_or_default();
    if catalog.is_empty() {
        return vec![sa_core::llm::ModelInfo::new(pinned, None, Vec::new())];
    }
    let at = catalog
        .iter()
        .position(|model| model.id == pinned)
        .unwrap_or(0);
    let mut ordered = catalog;
    if ordered.get(at).is_some_and(|model| model.id == pinned) {
        let chosen = ordered.remove(at);
        ordered.insert(0, chosen);
    } else {
        ordered.insert(0, sa_core::llm::ModelInfo::new(pinned, None, Vec::new()));
    }
    ordered
}

/// keeps asking an unreachable explicit provider for its catalog.
fn spawn_legacy_discovery(
    provider: Arc<dyn Provider>,
    slot: Arc<std::sync::Mutex<Vec<sa_core::llm::ModelInfo>>>,
) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(20)).await;
            if let Ok(mut found) = provider.list_models().await {
                if let Some(first) = found.first() {
                    tracing::info!(
                        model = %first.id,
                        context_limit = ?first.context_limit,
                        "resolved model from the endpoint"
                    );
                    let levels = sa_core::llm::effort_levels();
                    let default_effort = Some(sa_core::llm::DEFAULT_EFFORT_LEVEL.to_owned());
                    for model in &mut found {
                        model.effort_levels.clone_from(&levels);
                        model.default_effort.clone_from(&default_effort);
                    }
                    if let Ok(mut guard) = slot.lock() {
                        *guard = found;
                    }
                    return;
                }
            }
        }
    });
}

/// builds the model catalog, the mcp servers, the language servers and the manager.
///
/// `store` is where sessions live: the database in the state directory.
async fn host(
    cfg: &Config,
    provider: Option<Arc<dyn Provider>>,
    store: Store,
) -> Result<Host, DaemonError> {
    std::fs::create_dir_all(&cfg.state_dir)?;
    let (provider, models, providers) = provider_state(cfg, provider).await?;

    let keys = Arc::new(
        sa_core::keys::KeyStore::open(cfg.keys_path.clone(), cfg.key_dir.clone())
            .map_err(|err| DaemonError::Config(err.to_string()))?,
    );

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

    let mut manager_config = ManagerConfig::new(cfg.host_fingerprint.clone(), provider)
        .with_max_tokens(cfg.max_tokens)
        .with_lock_dir(cfg.runtime_dir.join("locks"))
        .with_checkpoint_dir(cfg.state_dir.join("checkpoints"))
        .with_spill_dir(cfg.state_dir.join("spill"))
        .with_projects_dir(cfg.projects_dir.clone())
        .with_context_dir(cfg.context_dir.clone())
        .with_turn_timeout_secs(cfg.turn_timeout_secs)
        .with_tool_timeout_secs(cfg.tool_timeout_secs)
        .with_aux_budget_secs(cfg.aux_budget_secs)
        .with_models(models)
        .with_mcp(mcp)
        .with_lsp(lsp)
        .with_web(
            cfg.web_search_endpoint.clone(),
            if cfg.web_allow_local_fetch {
                sa_core::web::LocalNetwork::Allowed
            } else {
                sa_core::web::LocalNetwork::Denied
            },
        )
        .with_shell(cfg.shell.clone())
        .with_keys(keys)
        .with_handover_dir(cfg.handover_dir.clone())
        .with_transfer_dir(cfg.transfer_dir.clone())
        .with_identity_path(cfg.identity_path.clone())
        .with_remote(cfg.remote.clone())
        .with_gate(cfg.gate.clone());
    if cfg.handover_only {
        manager_config = manager_config.with_handover_target();
    }
    if let Some(registry) = providers {
        manager_config = manager_config.with_providers(registry);
    }
    let manager = Arc::new(Manager::new(store, Arc::new(manager_config)));

    // a checkpoint nothing will restore is a leak. expire them at startup rather than on a
    // timer: a daemon that is not running has nothing to expire on behalf of.
    let expired = sa_core::workspace::expire_checkpoints(
        &cfg.state_dir.join("checkpoints"),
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

/// runs the daemon until `shutdown` resolves.
pub async fn run(
    mut cfg: Config,
    provider: Option<Arc<dyn Provider>>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), DaemonError> {
    socket::prepare_runtime_dir(&cfg.runtime_dir)?;
    cfg.host_fingerprint = own_fingerprint(&cfg.state_dir)?;
    let store = Store::open(&cfg.db_path)?;
    let Host {
        dispatcher,
        manager,
    } = host(&cfg, provider, store).await?;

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
                        drop(conn::reject(stream, error).await);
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

    drop(std::fs::remove_file(&cfg.socket_path));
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
