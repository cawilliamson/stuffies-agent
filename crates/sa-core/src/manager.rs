//! session manager: the only writer of session state.
//!
//! ownership fencing uses an integer epoch counter, never wall-clock time: clock skew between
//! a laptop and a server must not be load-bearing, and a lease that expires is a lease that
//! can expire early.

use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sa_proto::error::{code, RpcError};
use sa_proto::session::kinds;
use sa_proto::session::{
    AttachResult, CreateSessionResult, Event, ReplayResult, SessionState, SessionSummary,
    TurnStartResult, TurnStatus, Usage,
};
use serde_json::{json, Value};
use tokio::sync::mpsc;

use rig_core::catalog::ModelSpec;
use rig_core::conversation::{Conversation, Entry};
use rig_core::providers::registry::ProviderId;
use rig_memory::{
    apply_summary, estimate_tokens, merge_split_turn, prepare_compaction, summary_author,
    summary_request, summary_text, turn_prefix_request, CompactionSettings, SummaryState,
};

use crate::agent::{Agent, EventSink, ToolExecutor, TurnRequest};
use crate::keys::{KeyEntry, KeyError, KeyStore, KeySummary, KeysConfig};
use crate::llm::{message, Provider};
use crate::store::{NewSession, SessionRow, Store, StoreError};
use crate::tools::{GatedTools, ToolRegistry};
use crate::workspace::Gate as WorkspaceGate;
use std::fmt::Write as _;

/// the compaction settings: rig-memory's defaults (the pi coding agent's).
///
/// the default reserve is a fraction of a large window; a small model keeps a quarter of its
/// own window free instead rather than a reserve bigger than the window itself.
fn compaction_settings(limit: u64) -> CompactionSettings {
    let mut settings = CompactionSettings::default();
    #[expect(
        clippy::integer_division,
        reason = "a quarter of the token limit; the divisor is the constant 4"
    )]
    let quarter = limit / 4;
    settings.reserve_tokens = settings.reserve_tokens.min(quarter);
    settings.keep_recent_tokens = settings.keep_recent_tokens.min(quarter);
    settings
}

/// live queue bound for one client.
pub const CLIENT_QUEUE: usize = 4096;
/// the newest events the model's view is built from.
///
/// a window taken from seq 0 is the oldest events, which on a long session is the beginning
/// of a conversation that has moved on: the model then answers with the first few turns and
/// never sees the work in hand.
pub const VIEW_EVENTS: usize = 100_000;
/// how many events one read of the log asks for, so summing a session's cost reads the whole
/// log without holding all of it in memory at once.
pub const USAGE_PAGE: usize = 5_000;

/// the effort a turn is sent with when nothing better is known: the level this model is
/// known to think properly at, and never a request with no effort at all.
pub const DEFAULT_EFFORT: &str = crate::llm::DEFAULT_EFFORT_LEVEL;

/// the offered level closest to `wanted` on the ladder, the lower one on a tie so an
/// unknown level never silently costs more than was asked for.
fn nearest_level(levels: &[String], wanted: &str) -> String {
    let rank = |level: &str| {
        crate::llm::EFFORT_LEVELS
            .iter()
            .position(|(name, _)| *name == level)
    };
    let Some(target) = rank(wanted) else {
        return if levels.iter().any(|level| level == DEFAULT_EFFORT) {
            DEFAULT_EFFORT.to_owned()
        } else {
            levels.first().cloned().unwrap_or_else(|| wanted.to_owned())
        };
    };
    levels
        .iter()
        .min_by_key(|level| rank(level).map_or(usize::MAX, |at| at.abs_diff(target)))
        .cloned()
        .unwrap_or_else(|| wanted.to_owned())
}

/// why a manager operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ManagerError {
    /// the store refused the operation.
    #[error("store: {0}")]
    Store(#[from] StoreError),
    /// the request itself was refused with an rpc error.
    #[error("rpc: {0}")]
    Rpc(#[from] RpcError),
    /// the model endpoint failed.
    #[error("llm: {0}")]
    Llm(#[from] crate::llm::LlmError),
    /// the filesystem refused an operation.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl ManagerError {
    /// folds the error into the wire shape a client sees.
    #[must_use]
    pub fn into_rpc(self) -> RpcError {
        match self {
            Self::Rpc(err) => err,
            Self::Store(err) => RpcError::new(code::INTERNAL_ERROR, err.to_string()),
            Self::Llm(err) => RpcError::new(code::INTERNAL_ERROR, err.to_string()),
            Self::Io(err) => RpcError::new(code::INTERNAL_ERROR, err.to_string()),
        }
    }
}

fn not_found(id: &str) -> RpcError {
    RpcError::new(code::SESSION_NOT_FOUND, format!("session not found: {id}"))
}

/// the remote daemon a local daemon may hand projects to over the sa protocol.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RemoteEndpoint {
    /// host:port of the remote daemon's encrypted listener.
    pub addr: String,
    /// the remote daemon's pinned public key as hex.
    pub key: String,
}

impl RemoteEndpoint {
    /// a remote endpoint from its address and pinned hex key.
    #[must_use]
    pub fn new(addr: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            key: key.into(),
        }
    }
}

/// where a project transfer runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HandoverDirection {
    /// local to remote.
    Over,
    /// remote to local.
    Back,
}

impl HandoverDirection {
    /// the wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Over => "over",
            Self::Back => "back",
        }
    }
}

/// what an export started by a daemon offers to a puller.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct ExportInfo {
    /// the transfer id.
    pub transfer_id: String,
    /// total bytes of files in the project.
    pub bytes: u64,
    /// number of manifest entries.
    pub entries: u64,
}

/// the manager's dependencies and limits.
#[non_exhaustive]
pub struct ManagerConfig {
    /// a stable fingerprint of this host, for owner fencing.
    pub host_fingerprint: String,
    /// the model provider every turn streams from.
    pub provider: Arc<dyn Provider>,
    /// the managed provider registry, when this daemon exposes provider management.
    pub providers: Option<Arc<crate::providers::ProviderRegistry>>,
    /// the managed signing and push keys.
    pub keys: Arc<KeyStore>,
    /// the cap on output tokens per model call.
    pub max_tokens: Option<u64>,
    /// the directory holding the per-workspace lock files.
    pub lock_dir: PathBuf,
    /// where checkpoints live. outside the workspace, always.
    pub checkpoint_dir: PathBuf,
    /// where tool output too long for the context is kept whole.
    pub spill_dir: PathBuf,
    /// the root every session directory must live under, `<app_dir>/projects`.
    pub projects_dir: PathBuf,
    /// the context root, `<app_dir>/context`.
    pub context_dir: PathBuf,
    /// the deadline in seconds for one turn.
    pub turn_timeout_secs: u64,
    /// the deadline in seconds for one tool call. a call that runs past it is stopped and the
    /// timeout becomes the call's result, so the turn carries on rather than aborting.
    pub tool_timeout_secs: u64,
    /// how long an auxiliary model call (title, compaction) may take before it is abandoned.
    /// without this a stalled provider blocks the turn before the agent even starts.
    pub aux_budget_secs: u64,
    /// the endpoint `web_search` queries.
    pub web_search_endpoint: String,
    /// whether web fetch may reach loopback and private addresses.
    pub web_allow_local_fetch: bool,
    /// the shell `/term` opens on the daemon's host.
    pub shell: String,
    /// what the endpoint reports it serves. shared so a background refresher can fill it in.
    pub models: Arc<Mutex<Vec<crate::llm::ModelInfo>>>,
    /// the mcp servers this daemon reached. their tools join the built-ins for every turn.
    pub mcp: Arc<crate::mcp::Hub>,
    /// the language servers this daemon started. they answer about the code and report on
    /// what a turn changed.
    pub lsp: Arc<crate::lsp::Hub>,
    /// the check this workspace runs to say it is healthy, when it has one.
    ///
    /// configured rather than assumed: `sa` works in other people's repositories, and telling
    /// a model to run this project's gate in one of them is an instruction it cannot follow.
    /// absent means there is nothing to prove, and a goal the agent closed stays closed.
    pub gate: Option<Gate>,
    /// where per-project handover locks live.
    pub handover_dir: PathBuf,
    /// where temporary transfer archives live.
    pub transfer_dir: PathBuf,
    /// this daemon's device identity key, used to reach the remote daemon.
    pub identity_path: PathBuf,
    /// the remote daemon a local daemon may hand projects to.
    pub remote: Option<RemoteEndpoint>,
    /// this node is a handover target: direct project create/clone/delete is refused.
    pub handover_only: bool,
}

impl ManagerConfig {
    /// a config for `host_fingerprint` with sensible defaults and no provider-specific
    /// limits set; the `with_*` methods override what a deployment cares about.
    #[must_use]
    pub fn new(host_fingerprint: impl Into<String>, provider: Arc<dyn Provider>) -> Self {
        Self {
            host_fingerprint: host_fingerprint.into(),
            provider,
            providers: None,
            keys: Arc::new(KeyStore::empty()),
            max_tokens: None,
            lock_dir: PathBuf::new(),
            checkpoint_dir: PathBuf::new(),
            spill_dir: PathBuf::new(),
            projects_dir: PathBuf::new(),
            context_dir: PathBuf::new(),
            turn_timeout_secs: 1800,
            tool_timeout_secs: 600,
            aux_budget_secs: 30,
            web_search_endpoint: sa_paths::WebConfig::default().search_endpoint,
            web_allow_local_fetch: false,
            shell: sa_paths::DaemonConfig::default().shell,
            models: Arc::new(Mutex::new(Vec::new())),
            mcp: Arc::new(crate::mcp::Hub::empty()),
            lsp: Arc::new(crate::lsp::Hub::new()),
            gate: None,
            handover_dir: PathBuf::new(),
            transfer_dir: PathBuf::new(),
            identity_path: PathBuf::new(),
            remote: None,
            handover_only: false,
        }
    }

    /// the managed provider registry.
    #[must_use]
    pub fn with_providers(mut self, providers: Arc<crate::providers::ProviderRegistry>) -> Self {
        self.providers = Some(providers);
        self
    }

    /// the managed signing and push keys.
    #[must_use]
    pub fn with_keys(mut self, keys: Arc<KeyStore>) -> Self {
        self.keys = keys;
        self
    }

    /// the handover lock directory.
    #[must_use]
    pub fn with_handover_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.handover_dir = dir.into();
        self
    }

    /// the temporary transfer directory.
    #[must_use]
    pub fn with_transfer_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.transfer_dir = dir.into();
        self
    }

    /// this daemon's device identity path.
    #[must_use]
    pub fn with_identity_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.identity_path = path.into();
        self
    }

    /// the remote daemon endpoint for project handover.
    #[must_use]
    pub fn with_remote(mut self, remote: Option<RemoteEndpoint>) -> Self {
        self.remote = remote;
        self
    }

    /// mark this daemon as a handover target: it refuses direct project management.
    #[must_use]
    pub const fn with_handover_target(mut self) -> Self {
        self.handover_only = true;
        self
    }

    /// the web tool settings.
    #[must_use]
    pub fn with_web(
        mut self,
        search_endpoint: impl Into<String>,
        local: crate::web::LocalNetwork,
    ) -> Self {
        self.web_search_endpoint = search_endpoint.into();
        self.web_allow_local_fetch = matches!(local, crate::web::LocalNetwork::Allowed);
        self
    }

    /// the shell `/term` opens.
    #[must_use]
    pub fn with_shell(mut self, shell: impl Into<String>) -> Self {
        self.shell = shell.into();
        self
    }

    /// the cap on output tokens per model call.
    #[must_use]
    pub const fn with_max_tokens(mut self, max_tokens: Option<u64>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// the directory holding the per-workspace lock files.
    #[must_use]
    pub fn with_lock_dir(mut self, lock_dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = lock_dir.into();
        self
    }

    /// where checkpoints live. outside the workspace, always.
    #[must_use]
    pub fn with_checkpoint_dir(mut self, checkpoint_dir: impl Into<PathBuf>) -> Self {
        self.checkpoint_dir = checkpoint_dir.into();
        self
    }

    /// where tool output too long for the context is kept whole.
    #[must_use]
    pub fn with_spill_dir(mut self, spill_dir: impl Into<PathBuf>) -> Self {
        self.spill_dir = spill_dir.into();
        self
    }

    /// the root every session directory must live under.
    #[must_use]
    pub fn with_projects_dir(mut self, projects_dir: impl Into<PathBuf>) -> Self {
        self.projects_dir = projects_dir.into();
        self
    }

    /// the context root.
    #[must_use]
    pub fn with_context_dir(mut self, context_dir: impl Into<PathBuf>) -> Self {
        self.context_dir = context_dir.into();
        self
    }

    /// the deadline in seconds for one turn.
    #[must_use]
    pub const fn with_turn_timeout_secs(mut self, turn_timeout_secs: u64) -> Self {
        self.turn_timeout_secs = turn_timeout_secs;
        self
    }

    /// the deadline in seconds for one tool call.
    #[must_use]
    pub const fn with_tool_timeout_secs(mut self, tool_timeout_secs: u64) -> Self {
        self.tool_timeout_secs = tool_timeout_secs;
        self
    }

    /// how long an auxiliary model call may take before it is abandoned.
    #[must_use]
    pub const fn with_aux_budget_secs(mut self, aux_budget_secs: u64) -> Self {
        self.aux_budget_secs = aux_budget_secs;
        self
    }

    /// what the endpoint reports it serves, shared with a background refresher.
    #[must_use]
    pub fn with_models(mut self, models: Arc<Mutex<Vec<crate::llm::ModelInfo>>>) -> Self {
        self.models = models;
        self
    }

    /// the mcp servers this daemon reached.
    #[must_use]
    pub fn with_mcp(mut self, mcp: Arc<crate::mcp::Hub>) -> Self {
        self.mcp = mcp;
        self
    }

    /// the language servers this daemon started.
    #[must_use]
    pub fn with_lsp(mut self, lsp: Arc<crate::lsp::Hub>) -> Self {
        self.lsp = lsp;
        self
    }

    /// the verification command the workspace runs, when it has one.
    #[must_use]
    pub fn with_gate(mut self, gate: Option<Gate>) -> Self {
        self.gate = gate;
        self
    }
}

/// a workspace's own verification command, and the line it prints when it passed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Gate {
    /// the shell command the workspace runs to prove itself.
    pub command: String,
    /// the line the command prints when it passed.
    pub ok_line: String,
}

impl Gate {
    /// the verification command and the line that proves it passed.
    #[must_use]
    pub fn new(command: impl Into<String>, ok_line: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            ok_line: ok_line.into(),
        }
    }
}

/// whether a turn runs detached from the client that asked for it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Detach {
    /// the client holds its connection open for the turn.
    Attached,
    /// the turn runs without a client connection.
    Detached,
}

impl Detach {
    const fn is_detached(self) -> bool {
        matches!(self, Self::Detached)
    }
}

/// where a turn start came from.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnOrigin {
    /// a client asked for the turn.
    Client,
    /// a queued follow-up or goal nudge started after the previous turn ended.
    Queue,
}

/// which queue a queued message goes to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueKind {
    /// delivered between model round-trips.
    Steering,
    /// delivered after the running turn finishes.
    FollowUp,
}

/// how a turn ended, for deciding whether a goal keeps going.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TurnEnd {
    /// the turn reached its own end.
    Completed,
    /// a cancel, timeout or failure ended it early.
    Interrupted,
}

struct Subscription {
    conn: u64,
    session_id: String,
    exclude_kinds: Vec<String>,
}

struct RunningTurn {
    turn_id: String,
    cancel: Arc<AtomicBool>,
    /// when the turn started, so a status query can say how long it has been running
    /// rather than reporting the moment it was asked.
    since: i64,
}

/// what the operator queued while a session was running a turn.
///
/// the queue belongs to the session, not to one turn: a follow-up outlives the turn that
/// was running when it was typed, and continues the session as the next one.
#[derive(Default)]
struct Queue {
    /// delivered between model round-trips, one per round-trip.
    steering: Vec<String>,
    /// delivered after the running turn finishes, as a new turn.
    follow_up: Vec<String>,
}

impl Queue {
    fn state(&self) -> sa_proto::session::QueueState {
        sa_proto::session::QueueState::new(self.steering.clone(), self.follow_up.clone())
    }
}

#[derive(Default)]
struct Inner {
    next_conn: u64,
    next_sub: u64,
    conns: HashMap<u64, mpsc::Sender<Value>>,
    subs: HashMap<u64, Subscription>,
    turns: HashMap<String, RunningTurn>,
    queues: HashMap<String, Queue>,
    /// sessions between one turn ending and its queued successor starting: the slot is
    /// briefly free, and treating that as idle let a caller start a turn into the gap.
    starting: HashSet<String>,
}

/// what the goal loop knows about a session, read back from its own log.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[non_exhaustive]
pub struct GoalStatus {
    /// whether the goal loop is running.
    pub active: bool,
    /// the goal as the operator stated it.
    pub text: String,
    /// how many nudge turns have run.
    pub iterations: u32,
    /// the cap on nudges.
    pub max_iterations: u32,
    /// the closing summary, once it has ended.
    pub summary: Option<String>,
}

/// what a caller asks a turn to be.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct NewTurn<'a> {
    /// the session to run in.
    pub session_id: &'a str,
    /// the prompt to answer.
    pub prompt: &'a str,
    /// images attached to the prompt.
    pub images: &'a [sa_proto::session::ImageAttachment],
    /// run without holding a client connection open.
    pub detach: bool,
    /// the client that asked, when one did.
    pub client: Option<&'a str>,
    /// the interrupted turn this one carries on from, when it does.
    pub resumed_from: Option<&'a str>,
    /// continue the last assistant message rather than answering a new prompt.
    pub continue_final: bool,
}

impl<'a> NewTurn<'a> {
    /// a turn asked for by a client, with no interruption behind it.
    #[must_use]
    pub const fn new(session_id: &'a str, prompt: &'a str) -> Self {
        Self {
            session_id,
            prompt,
            images: &[],
            detach: false,
            client: None,
            resumed_from: None,
            continue_final: false,
        }
    }

    /// continue the last assistant message rather than answering a new prompt.
    #[must_use]
    pub const fn continuing_final(mut self) -> Self {
        self.continue_final = true;
        self
    }

    /// run without holding a client connection open.
    #[must_use]
    pub const fn detached(mut self) -> Self {
        self.detach = true;
        self
    }

    /// the client that asked, when one did.
    #[must_use]
    pub const fn with_client(mut self, client: &'a str) -> Self {
        self.client = Some(client);
        self
    }

    /// attach images to the prompt.
    #[must_use]
    pub const fn with_images(mut self, images: &'a [sa_proto::session::ImageAttachment]) -> Self {
        self.images = images;
        self
    }

    /// carry on from the interrupted turn with this id.
    #[must_use]
    pub const fn resumed_from(mut self, turn_id: &'a str) -> Self {
        self.resumed_from = Some(turn_id);
        self
    }
}

/// one turn's inputs, as the task that runs it needs them.
///
/// bundled rather than passed one at a time: the list was long enough that adding a field to a
/// turn meant changing the signature, the call and the destructuring, and three edits for one
/// fact is three chances to miss one.
struct TurnRun {
    session_id: String,
    turn_id: String,
    /// the seq of this turn's `turn.started`, so a turn that dies mid-call can close exactly
    /// the calls it announced.
    started_seq: u64,
    prompt: String,
    images: Vec<sa_proto::session::ImageAttachment>,
    row: SessionRow,
    model: String,
    effort: String,
    cancel: Arc<AtomicBool>,
    detach: Detach,
    continue_final: bool,
}

/// the live daemon state: the store, the config and what is running now.
///
/// every method acquires `inner` briefly; a turn does its model call and tool work without
/// holding it, so one stalled endpoint cannot block another session.
pub struct Manager {
    store: Store,
    config: Arc<ManagerConfig>,
    /// what keeps two sessions writing one repository apart. held for a mutating tool call,
    /// never for a turn, so model round-trips in one repository overlap.
    gate: Arc<WorkspaceGate>,
    inner: Mutex<Inner>,
    /// files each session has read or written, so a later turn may replace what it saw.
    seen: Mutex<HashMap<String, rig_tools::Seen>>,
    /// transfers currently staged on this daemon.
    transfers: Mutex<HashMap<String, TransferJob>>,
}

#[derive(Debug, Clone)]
struct TransferJob {
    kind: TransferKind,
    archive: PathBuf,
    group: String,
    name: String,
    previous_lock: Option<String>,
    manifest: Vec<crate::transfer::ManifestEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferKind {
    Import,
    Export,
}

impl Manager {
    /// a manager over the store and the configuration.
    #[must_use]
    pub fn new(store: Store, config: Arc<ManagerConfig>) -> Self {
        let gate = Arc::new(WorkspaceGate::new(config.lock_dir.clone()));
        Self {
            store,
            config,
            gate,
            inner: Mutex::new(Inner::default()),
            seen: Mutex::new(HashMap::new()),
            transfers: Mutex::new(HashMap::new()),
        }
    }

    /// the store this manager reads and writes.
    #[must_use]
    pub const fn store(&self) -> &Store {
        &self.store
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, ManagerError> {
        self.inner.lock().map_err(|err| {
            ManagerError::Rpc(RpcError::new(
                code::INTERNAL_ERROR,
                format!("manager lock: {err}"),
            ))
        })
    }

    // ---- connections ------------------------------------------------

    /// registers a connection and returns the channel its events are pushed to.
    pub fn register_connection(&self) -> Result<(u64, mpsc::Receiver<Value>), ManagerError> {
        let (tx, rx) = mpsc::channel(CLIENT_QUEUE);
        let mut inner = self.lock()?;
        inner.next_conn = inner.next_conn.saturating_add(1);
        let id = inner.next_conn;
        inner.conns.insert(id, tx);
        Ok((id, rx))
    }

    /// forgets a connection and its subscriptions.
    pub fn drop_connection(&self, conn: u64) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.conns.remove(&conn);
            inner.subs.retain(|_, sub| sub.conn != conn);
        }
    }

    /// tells every connected client that the set of sessions changed, so each window can
    /// bring its tab strip back in line. sessions are not owned by a client, so this is a
    /// plain announcement rather than a handover.
    fn announce_sessions(&self) {
        let Ok(inner) = self.inner.lock() else { return };
        for conn in inner.conns.keys().copied() {
            Self::push(
                &inner,
                conn,
                json!({"jsonrpc": "2.0", "method": "sessions.changed", "params": {}}),
            );
        }
    }

    /// pushes one notification to a single connection.
    ///
    /// a terminal's output goes to the connection that opened it and nowhere else, which
    /// is what this is for: it is not part of any session's log and no other client sees it.
    pub fn notify(&self, conn: u64, method: &str, params: &Value) {
        let Ok(inner) = self.inner.lock() else { return };
        Self::push(
            &inner,
            conn,
            json!({"jsonrpc": "2.0", "method": method, "params": params}),
        );
    }

    fn push(inner: &Inner, conn: u64, value: Value) {
        if let Some(tx) = inner.conns.get(&conn) {
            if tx.try_send(value).is_err() {
                tracing::debug!(conn, "client queue full, notification dropped");
            }
        }
    }

    fn notify_event(&self, session_id: &str, seq: u64, kind: &str, payload: &Value) {
        let Ok(inner) = self.inner.lock() else { return };
        for sub in inner.subs.values() {
            if sub.session_id != session_id {
                continue;
            }
            if sub.exclude_kinds.iter().any(|excluded| excluded == kind) {
                continue;
            }
            let event = json!({
                "session_id": session_id,
                "seq": seq,
                "kind": kind,
                "payload": payload,
            });
            Self::push(
                &inner,
                sub.conn,
                json!({"jsonrpc": "2.0", "method": "event", "params": event}),
            );
        }
    }

    // ---- events -----------------------------------------------------

    /// appends an event and pushes it to the session's subscribers.
    pub fn append(&self, session_id: &str, kind: &str, payload: &Value) -> Result<u64, StoreError> {
        // the store stamps the payload version and hands back what it wrote, so what is pushed
        // to a subscriber is exactly what a replay of the log will show.
        let (seq, stored) = self.store.append_event_stored(session_id, kind, payload)?;
        self.notify_event(session_id, seq, kind, &stored);
        Ok(seq)
    }

    // ---- sessions ---------------------------------------------------

    /// creates a session in `cwd`, named after the title or the directory.
    pub fn create_session(
        &self,
        cwd: &str,
        title: Option<String>,
        client: &str,
    ) -> Result<CreateSessionResult, ManagerError> {
        let id = uuid::Uuid::new_v4().to_string();
        // an explicit title is the operator's choice and is never overwritten by the model.
        let titled = title.is_some();
        let canonical = self.project_dir(cwd)?;
        let row = self.store.create_session(&NewSession {
            id: id.clone(),
            title: title.unwrap_or_else(|| default_title(&canonical)),
            cwd: canonical.display().to_string(),
            repo_id: None,
            model: {
                let model = self.default_model();
                (!model.is_empty()).then_some(model)
            },
            // the model's configured default level, or the known-good high level when it
            // has none: a request that carries no effort at all leaves the model to guess
            // how hard to think, which is neither predictable nor what the operator asked
            // for.
            effort: Some(self.default_effort_for(&self.default_model())),
            owner_host: self.config.host_fingerprint.clone(),
            owner_epoch: 0,
        })?;

        let seq = self.append(
            &id,
            kinds::SESSION_CREATED,
            &json!({
                "title": row.title,
                "cwd": row.cwd,
                "client": client,
                "titled": titled,
                "owner": {
                    "host_fingerprint": self.config.host_fingerprint,
                    "epoch": 0,
                },
                "knowledge_namespaces": ["shared"],
            }),
        )?;

        // what the model will be given for this directory, recorded so the operator can
        // see it rather than guess.
        drop(self.announce_context(&id, &row.cwd));

        self.announce_sessions();
        Ok(CreateSessionResult::new(id, seq))
    }

    /// what the endpoint reports it serves. may be empty until discovery succeeds.
    #[must_use]
    pub fn models(&self) -> Vec<crate::llm::ModelInfo> {
        self.config
            .models
            .lock()
            .map(|models| models.clone())
            .unwrap_or_default()
    }

    /// the model turns use when a session has not selected one. empty when not yet known.
    #[must_use]
    pub fn default_model(&self) -> String {
        self.served_model(|_| true)
            .map(|model| model.id)
            .unwrap_or_default()
    }

    /// what the endpoint said about one model. one lock, one lookup: every caller below
    /// asks the same question, and none of them needs the whole catalog.
    fn served_model(
        &self,
        which: impl Fn(&crate::llm::ModelInfo) -> bool,
    ) -> Option<crate::llm::ModelInfo> {
        self.config
            .models
            .lock()
            .ok()?
            .iter()
            .find(|model| which(model))
            .cloned()
    }

    /// the context window for a model, as the endpoint advertised it. `None` means unknown,
    /// and nothing downstream pretends otherwise.
    #[must_use]
    pub fn context_limit(&self, model: &str) -> Option<u64> {
        self.served_model(|known| known.id == model)
            .and_then(|known| known.context_limit)
    }

    /// the mcp servers this daemon reached, for the operator to inspect.
    #[must_use]
    pub fn mcp_status(&self) -> Vec<crate::mcp::ServerStatus> {
        self.config.mcp.status()
    }

    /// the language servers this build knows about, and which are installed and running.
    #[must_use]
    pub fn lsp_status(&self) -> Vec<crate::lsp::ServerStatus> {
        self.config.lsp.status()
    }

    /// the managed provider profiles and the providers rig supports.
    pub fn provider_list(
        &self,
    ) -> Result<crate::providers::ProviderList, crate::providers::ProviderError> {
        self.config
            .providers
            .as_ref()
            .map(|providers| providers.view())
            .ok_or_else(|| {
                crate::providers::ProviderError::Invalid(
                    "provider management is not enabled".to_owned(),
                )
            })
    }

    /// saves a provider profile.
    pub fn save_provider(
        &self,
        profile: sa_paths::ProviderProfile,
    ) -> Result<crate::providers::ProviderList, crate::providers::ProviderError> {
        self.config
            .providers
            .as_ref()
            .ok_or_else(|| {
                crate::providers::ProviderError::Invalid(
                    "provider management is not enabled".to_owned(),
                )
            })?
            .save(profile)
    }

    /// deletes a provider profile.
    pub fn delete_provider(
        &self,
        id: &str,
    ) -> Result<crate::providers::ProviderList, crate::providers::ProviderError> {
        self.config
            .providers
            .as_ref()
            .ok_or_else(|| {
                crate::providers::ProviderError::Invalid(
                    "provider management is not enabled".to_owned(),
                )
            })?
            .delete(id)
    }

    /// activates a provider profile.
    pub fn activate_provider(
        &self,
        id: &str,
    ) -> Result<crate::providers::ProviderList, crate::providers::ProviderError> {
        self.config
            .providers
            .as_ref()
            .ok_or_else(|| {
                crate::providers::ProviderError::Invalid(
                    "provider management is not enabled".to_owned(),
                )
            })?
            .activate(id)
    }

    /// starts a non-blocking verification of a provider profile, pushing
    /// `provider.verify.done` or `provider.verify.error` to `conn` when it finishes.
    ///
    /// returns the job id at once so the form can keep accepting keys while the endpoint is
    /// checked. the profile is not saved.
    pub fn start_verify_provider(
        self: &Arc<Self>,
        conn: u64,
        profile: sa_paths::ProviderProfile,
    ) -> Result<String, crate::providers::ProviderError> {
        let registry = self.config.providers.as_ref().ok_or_else(|| {
            crate::providers::ProviderError::Invalid(
                "provider management is not enabled".to_owned(),
            )
        })?;
        let profile = registry.prepare_profile(profile)?;
        let timeout = registry.http_timeout();
        let job_id = uuid::Uuid::new_v4().to_string();
        let manager = Arc::clone(self);
        let job = job_id.clone();
        tokio::spawn(async move {
            let started = crate::clock::now();
            let result = match crate::llm::RigProvider::from_profile(&profile, timeout) {
                Ok(provider) => provider.verify().await,
                Err(err) => Err(err),
            };
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            match result {
                Ok(models) => manager.notify(
                    conn,
                    "provider.verify.done",
                    &json!({
                        "job_id": job,
                        "models": models,
                        "latency_ms": latency_ms,
                    }),
                ),
                Err(err) => manager.notify(
                    conn,
                    "provider.verify.error",
                    &json!({"job_id": job, "error": err.to_string()}),
                ),
            }
        });
        Ok(job_id)
    }

    /// the managed signing and push keys, without private material.
    pub fn key_list(&self) -> Result<Vec<KeySummary>, KeyError> {
        self.config.keys.list()
    }

    /// every managed key with private material and the scope selections, for syncing to
    /// another node.
    pub fn key_export(&self) -> Result<KeysConfig, KeyError> {
        self.config.keys.export()
    }

    /// adds or replaces a managed key.
    pub fn key_add(&self, entry: KeyEntry) -> Result<Vec<KeySummary>, KeyError> {
        self.config.keys.add(entry)
    }

    /// removes a managed key.
    pub fn key_delete(&self, name: &str) -> Result<Vec<KeySummary>, KeyError> {
        self.config.keys.delete(name)
    }

    /// replaces the selection for one group or project scope.
    pub fn key_select(&self, scope: &str, names: Vec<String>) -> Result<Vec<KeySummary>, KeyError> {
        self.config.keys.select(scope, names)
    }

    /// replaces the key store with a snapshot from another node.
    pub fn key_sync(&self, snapshot: KeysConfig) -> Result<Vec<KeySummary>, KeyError> {
        self.config.keys.sync(snapshot)
    }

    /// the git environment for a workspace, from the managed keys. a key error is logged
    /// and ignored so a bad key never breaks a turn that does not need git.
    #[must_use]
    pub fn key_env_for(&self, workspace: &std::path::Path) -> Vec<(String, String)> {
        match self
            .config
            .keys
            .git_env(workspace, &self.config.projects_dir)
        {
            Ok(env) => env,
            Err(err) => {
                tracing::warn!(%err, "managed git keys unavailable");
                Vec::new()
            }
        }
    }

    /// whether this node refuses direct project create/clone/delete.
    #[must_use]
    pub fn handover_only(&self) -> bool {
        self.config.handover_only
    }

    /// the reason a project is locked for handover, when it is.
    #[must_use]
    pub fn project_lock_reason(&self, group: &str, name: &str) -> Option<String> {
        let path = self.lock_file(group, name)?;
        let body = std::fs::read_to_string(path).ok()?;
        serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|value| {
                value
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| Some("locked".to_owned()))
    }

    /// whether `cwd` belongs to a locked project, with its key and reason.
    #[must_use]
    pub fn project_lock_for_cwd(&self, cwd: &str) -> Option<(String, String)> {
        let project = crate::project::containing(&self.config.projects_dir, Path::new(cwd))?;
        let reason = self.project_lock_reason(&project.group, &project.name)?;
        Some((project.key(), reason))
    }

    fn lock_file(&self, group: &str, name: &str) -> Option<PathBuf> {
        if self.config.handover_dir.as_os_str().is_empty() {
            return None;
        }
        Some(
            self.config
                .handover_dir
                .join(group)
                .join(format!("{name}.lock")),
        )
    }

    fn set_lock_reason(
        &self,
        group: &str,
        name: &str,
        reason: Option<&str>,
    ) -> Result<(), ManagerError> {
        let Some(path) = self.lock_file(group, name) else {
            return match reason {
                Some(_) => Err(ManagerError::Rpc(RpcError::new(
                    code::INTERNAL_ERROR,
                    "handover directory is not configured".to_owned(),
                ))),
                None => Ok(()),
            };
        };
        match reason {
            Some(reason) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let body = json!({"reason": reason}).to_string();
                std::fs::write(&path, body)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                }
            }
            None => {
                if let Err(err) = std::fs::remove_file(&path) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        return Err(ManagerError::Io(err));
                    }
                }
            }
        }
        Ok(())
    }

    /// how many sessions in the project currently have a turn in flight.
    fn project_busy(&self, group: &str, name: &str) -> Result<usize, ManagerError> {
        let key = format!("{group}/{name}");
        let sessions = self.store.list_sessions()?;
        let affected: Vec<String> = sessions
            .into_iter()
            .filter(|session| {
                crate::project::containing(&self.config.projects_dir, Path::new(&session.cwd))
                    .is_some_and(|project| project.key() == key)
            })
            .map(|session| session.id)
            .collect();
        let inner = self.lock()?;
        Ok(affected
            .iter()
            .filter(|id| inner.turns.contains_key(id.as_str()))
            .count())
    }

    fn transfer_archive(&self) -> Result<PathBuf, ManagerError> {
        let dir = &self.config.transfer_dir;
        if dir.as_os_str().is_empty() {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INTERNAL_ERROR,
                "transfer directory is not configured".to_owned(),
            )));
        }
        std::fs::create_dir_all(dir)?;
        Ok(dir.join(format!("transfer-{}.archive", uuid::Uuid::new_v4())))
    }

    fn invalid(message: impl Into<String>) -> ManagerError {
        ManagerError::Rpc(RpcError::new(code::INVALID_PARAMS, message.into()))
    }

    /// starts an asynchronous local-to-remote handover, pushing `project.handover.*`
    /// notifications to `conn`. returns the job id at once.
    pub fn start_handover(
        self: &Arc<Self>,
        conn: u64,
        group: &str,
        name: &str,
    ) -> Result<String, ManagerError> {
        crate::project::parse_key(&format!("{group}/{name}"))
            .map_err(|err| Self::invalid(err.to_string()))?;
        let path = crate::project::project_path(&self.config.projects_dir, group, name);
        if !path.is_dir() {
            return Err(Self::invalid(format!("no such project: {group}/{name}")));
        }
        if let Some(reason) = self.project_lock_reason(group, name) {
            return Err(Self::invalid(format!(
                "project {group}/{name} is locked: {reason}"
            )));
        }
        if self.project_busy(group, name)? > 0 {
            return Err(Self::invalid(format!(
                "project {group}/{name} has a turn in flight; finish it before handing over"
            )));
        }
        let remote =
            self.config.remote.clone().ok_or_else(|| {
                Self::invalid("no remote daemon configured for handover".to_owned())
            })?;
        self.set_lock_reason(group, name, Some("handing over to remote"))?;
        let job_id = uuid::Uuid::new_v4().to_string();
        let manager = Arc::clone(self);
        let job = job_id.clone();
        let group = group.to_owned();
        let name = name.to_owned();
        tokio::spawn(async move {
            let result = manager
                .run_handover(conn, &job, &group, &name, &remote)
                .await;
            match result {
                Ok(()) => {
                    drop(manager.set_lock_reason(&group, &name, Some("handed over to remote")));
                    manager.notify(
                        conn,
                        "project.handover.done",
                        &json!({"job_id": job, "group": group, "name": name, "direction": "over"}),
                    );
                }
                Err(err) => {
                    if let Ok(mut client) = manager.connect_remote(&remote).await {
                        drop(
                            client
                                .call(
                                    "project.transfer.abort",
                                    json!({"group": group, "name": name}),
                                )
                                .await,
                        );
                    }
                    drop(manager.set_lock_reason(&group, &name, None));
                    manager.notify(
                        conn,
                        "project.handover.error",
                        &json!({"job_id": job, "error": err}),
                    );
                }
            }
        });
        Ok(job_id)
    }

    async fn run_handover(
        self: &Arc<Self>,
        conn: u64,
        job: &str,
        group: &str,
        name: &str,
        remote: &RemoteEndpoint,
    ) -> Result<(), String> {
        self.notify_progress(conn, job, group, name, "over", "connecting", 0, 0, 0, 0);
        let remote_client = self.connect_remote(remote).await?;
        let mut remote_client = remote_client;
        let started = remote_client
            .call(
                "project.transfer.import.begin",
                json!({"group": group, "name": name}),
            )
            .await
            .map_err(|err| format!("remote import begin failed: {err}"))?;
        let transfer_id = started
            .get("transfer_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let archive = self.transfer_archive().map_err(|err| err.to_string())?;
        let build = {
            let manager = Arc::clone(self);
            let archive = archive.clone();
            let source = crate::project::project_path(&self.config.projects_dir, group, name);
            let job = job.to_owned();
            let group = group.to_owned();
            let name = name.to_owned();
            tokio::task::spawn_blocking(move || {
                crate::transfer::build_archive(&source, &archive, |progress| {
                    manager.notify_progress(
                        conn,
                        &job,
                        &group,
                        &name,
                        "over",
                        "archiving",
                        progress.bytes_done,
                        progress.bytes_total,
                        progress.entries_done,
                        progress.entries_total,
                    );
                })
            })
            .await
            .map_err(|err| format!("archive task failed: {err}"))
        }
        .and_then(|result| result.map_err(|err| err.to_string()))?;
        let archive_bytes = std::fs::metadata(&archive)
            .map_err(|err| err.to_string())?
            .len();
        let mut file = std::fs::File::open(&archive).map_err(|err| err.to_string())?;
        let mut sent = 0_u64;
        let mut buffer = vec![0_u8; crate::transfer::CHUNK_BYTES];
        loop {
            let read = file.read(&mut buffer).map_err(|err| err.to_string())?;
            if read == 0 {
                break;
            }
            let chunk = buffer.get(..read).unwrap_or_default();
            let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, chunk);
            remote_client
                .call(
                    "project.transfer.import.write",
                    json!({"transfer_id": transfer_id, "data": data}),
                )
                .await
                .map_err(|err| format!("remote import write failed: {err}"))?;
            sent = sent.saturating_add(read as u64);
            self.notify_progress(
                conn,
                job,
                group,
                name,
                "over",
                "syncing",
                sent,
                archive_bytes,
                build.entries_done,
                build.entries_total,
            );
        }
        // the sessions working in the project come with it, staged in `relocating` state:
        // the operator carries on prompting from the same client, only now the turns run
        // on the remote host, and closing the client leaves them running there.
        let moved = self
            .send_sessions(conn, job, group, name, "over", &mut remote_client)
            .await?;
        remote_client
            .call(
                "project.transfer.import.finish",
                json!({"transfer_id": transfer_id}),
            )
            .await
            .map_err(|err| format!("remote import finish failed: {err}"))?;
        drop(file);
        drop(std::fs::remove_file(&archive));
        self.live_sessions(&mut remote_client, &moved).await?;
        let ids: Vec<String> = moved.into_iter().map(|(id, _)| id).collect();
        self.relocate_sessions(&ids)
            .map_err(|err| err.to_string())?;
        Ok(())
    }

    /// sends a project's sessions to the daemon receiving them: the row first, then the log
    /// in pages. returns each session's id and the state its source held.
    async fn send_sessions(
        &self,
        conn: u64,
        job: &str,
        group: &str,
        name: &str,
        direction: &str,
        remote: &mut sa_client::Client,
    ) -> Result<Vec<(String, SessionState)>, String> {
        let moves = self
            .export_project_sessions(group, name)
            .map_err(|err| err.to_string())?;
        let total = u64::try_from(moves.len()).unwrap_or(u64::MAX);
        let mut out = Vec::new();
        for (index, session) in moves.iter().enumerate() {
            self.notify_progress(
                conn,
                job,
                group,
                name,
                direction,
                "sessions",
                0,
                0,
                u64::try_from(index).unwrap_or(u64::MAX),
                total,
            );
            remote
                .call(
                    "session.transfer.begin",
                    json!({
                        "group": group,
                        "name": name,
                        "session": serde_json::to_value(session)
                            .map_err(|err| err.to_string())?,
                    }),
                )
                .await
                .map_err(|err| format!("remote session begin failed: {err}"))?;
            let mut from_seq = 0_u64;
            loop {
                let page = self
                    .transfer_session_events(&session.id, from_seq, 500)
                    .map_err(|err| err.to_string())?;
                if !page.events.is_empty() {
                    remote
                        .call(
                            "session.transfer.write",
                            json!({"session_id": session.id, "events": page.events}),
                        )
                        .await
                        .map_err(|err| format!("remote session write failed: {err}"))?;
                }
                if !page.more {
                    break;
                }
                from_seq = page.next_seq;
            }
            out.push((session.id.clone(), session.state));
        }
        self.notify_progress(
            conn, job, group, name, direction, "sessions", 0, 0, total, total,
        );
        Ok(out)
    }

    /// makes the sessions that just arrived live on the daemon that took them.
    async fn live_sessions(
        &self,
        remote: &mut sa_client::Client,
        moved: &[(String, SessionState)],
    ) -> Result<(), String> {
        for (id, state) in moved {
            remote
                .call(
                    "session.transfer.finish",
                    json!({"session_id": id, "state": state}),
                )
                .await
                .map_err(|err| format!("remote session finish failed: {err}"))?;
        }
        Ok(())
    }

    /// starts an asynchronous remote-to-local handback, pushing `project.handover.*`
    /// notifications to `conn`. returns the job id at once.
    pub fn start_handback(
        self: &Arc<Self>,
        conn: u64,
        group: &str,
        name: &str,
    ) -> Result<String, ManagerError> {
        crate::project::parse_key(&format!("{group}/{name}"))
            .map_err(|err| Self::invalid(err.to_string()))?;
        let Some(previous) = self.project_lock_reason(group, name) else {
            return Err(Self::invalid(format!(
                "project {group}/{name} is not handed over"
            )));
        };
        let remote =
            self.config.remote.clone().ok_or_else(|| {
                Self::invalid("no remote daemon configured for handover".to_owned())
            })?;
        self.set_lock_reason(group, name, Some("handing back to local"))?;
        let job_id = uuid::Uuid::new_v4().to_string();
        let manager = Arc::clone(self);
        let job = job_id.clone();
        let group = group.to_owned();
        let name = name.to_owned();
        tokio::spawn(async move {
            let result = manager
                .run_handback(conn, &job, &group, &name, &remote)
                .await;
            match result {
                Ok(()) => {
                    drop(manager.set_lock_reason(&group, &name, None));
                    manager.notify(
                        conn,
                        "project.handover.done",
                        &json!({"job_id": job, "group": group, "name": name, "direction": "back"}),
                    );
                }
                Err(err) => {
                    if let Ok(mut client) = manager.connect_remote(&remote).await {
                        drop(
                            client
                                .call(
                                    "project.transfer.abort",
                                    json!({"group": group, "name": name}),
                                )
                                .await,
                        );
                    }
                    manager.drop_relocating_sessions(&group, &name);
                    drop(manager.set_lock_reason(&group, &name, Some(&previous)));
                    manager.notify(
                        conn,
                        "project.handover.error",
                        &json!({"job_id": job, "error": err}),
                    );
                }
            }
        });
        Ok(job_id)
    }

    async fn run_handback(
        self: &Arc<Self>,
        conn: u64,
        job: &str,
        group: &str,
        name: &str,
        remote: &RemoteEndpoint,
    ) -> Result<(), String> {
        self.notify_progress(conn, job, group, name, "back", "connecting", 0, 0, 0, 0);
        let mut remote_client = self.connect_remote(remote).await?;
        let started = remote_client
            .call(
                "project.transfer.export.begin",
                json!({"group": group, "name": name}),
            )
            .await
            .map_err(|err| format!("remote export begin failed: {err}"))?;
        let transfer_id = started
            .get("transfer_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let total_entries = started.get("entries").and_then(Value::as_u64).unwrap_or(0);
        // the sessions the remote host worked in travel back before its copy goes: they
        // land here in `relocating` state and go live once the project is in place.
        let received = self
            .pull_sessions(conn, job, group, name, &mut remote_client)
            .await?;

        let local_path = crate::project::project_path(&self.config.projects_dir, group, name);
        let local_manifest = if local_path.exists() {
            let manager = Arc::clone(self);
            let path = local_path.clone();
            let job = job.to_owned();
            let group = group.to_owned();
            let name = name.to_owned();
            tokio::task::spawn_blocking(move || {
                crate::transfer::build_manifest(&path, |progress| {
                    manager.notify_progress(
                        conn,
                        &job,
                        &group,
                        &name,
                        "back",
                        "scanning",
                        progress.bytes_done,
                        progress.bytes_total,
                        progress.entries_done,
                        progress.entries_total,
                    );
                })
            })
            .await
            .map_err(|err| format!("local manifest task failed: {err}"))?
            .map_err(|err| err.to_string())?
        } else {
            Vec::new()
        };

        let mut remote_manifest = Vec::new();
        let mut offset = 0_usize;
        loop {
            let page = remote_client
                .call(
                    "project.transfer.export.manifest",
                    json!({"transfer_id": transfer_id, "offset": offset, "limit": 200}),
                )
                .await
                .map_err(|err| format!("remote manifest failed: {err}"))?;
            let entries: Vec<crate::transfer::ManifestEntry> =
                serde_json::from_value(page.get("entries").cloned().unwrap_or_else(|| json!([])))
                    .map_err(|err| format!("bad remote manifest: {err}"))?;
            let got = entries.len();
            remote_manifest.extend(entries);
            offset = offset.saturating_add(got);
            let total = page
                .get("total")
                .and_then(Value::as_u64)
                .unwrap_or(total_entries);
            self.notify_progress(
                conn,
                job,
                group,
                name,
                "back",
                "comparing",
                0,
                0,
                u64::try_from(offset).unwrap_or(u64::MAX),
                total,
            );
            if got == 0 || usize::try_from(total).unwrap_or(usize::MAX) <= offset {
                break;
            }
        }

        let staging = self
            .config
            .projects_dir
            .join(format!(".sa-transfer-{}", uuid::Uuid::new_v4()));
        let local_root = local_path.exists().then_some(local_path.as_path());
        let plan = crate::transfer::prepare_staging(
            local_root,
            &local_manifest,
            &remote_manifest,
            &staging,
            |progress| {
                self.notify_progress(
                    conn,
                    job,
                    group,
                    name,
                    "back",
                    "preparing",
                    0,
                    0,
                    progress.entries_done,
                    progress.entries_total,
                );
            },
        )
        .map_err(|err| err.to_string())?;
        let sizes: HashMap<&str, u64> = remote_manifest
            .iter()
            .map(|entry| (entry.path.as_str(), entry.size))
            .collect();
        let total_needed = plan.needed_bytes;
        let mut synced = 0_u64;
        if !plan.needed.is_empty() {
            self.notify_progress(
                conn,
                job,
                group,
                name,
                "back",
                "syncing",
                0,
                total_needed,
                plan.entries,
                plan.entries,
            );
        }
        let local_archive = self.transfer_archive().map_err(|err| err.to_string())?;
        for batch in plan.needed.chunks(200) {
            let batch_content: u64 = batch
                .iter()
                .filter_map(|path| sizes.get(path.as_str()))
                .copied()
                .sum();
            let selected = remote_client
                .call(
                    "project.transfer.export.select",
                    json!({"transfer_id": transfer_id, "paths": batch}),
                )
                .await
                .map_err(|err| format!("remote select failed: {err}"))?;
            let archive_bytes = selected.get("bytes").and_then(Value::as_u64).unwrap_or(0);
            let mut file = std::fs::File::create(&local_archive).map_err(|err| err.to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                drop(file.set_permissions(std::fs::Permissions::from_mode(0o600)));
            }
            let mut read_offset = 0_u64;
            while read_offset < archive_bytes {
                let part = remote_client
                    .call(
                        "project.transfer.export.read",
                        json!({"transfer_id": transfer_id, "offset": read_offset}),
                    )
                    .await
                    .map_err(|err| format!("remote read failed: {err}"))?;
                let data = part.get("data").and_then(Value::as_str).unwrap_or_default();
                let bytes =
                    base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
                        .map_err(|err| format!("bad transfer chunk: {err}"))?;
                if bytes.is_empty() {
                    return Err("remote export ended early".to_owned());
                }
                file.write_all(&bytes).map_err(|err| err.to_string())?;
                read_offset = read_offset.saturating_add(bytes.len() as u64);
                let fraction = read_offset
                    .saturating_mul(batch_content)
                    .checked_div(archive_bytes)
                    .unwrap_or(0);
                self.notify_progress(
                    conn,
                    job,
                    group,
                    name,
                    "back",
                    "syncing",
                    synced.saturating_add(fraction),
                    total_needed,
                    plan.entries,
                    plan.entries,
                );
            }
            file.flush().map_err(|err| err.to_string())?;
            drop(file);
            crate::transfer::extract_archive(&local_archive, &staging, |_| {})
                .map_err(|err| err.to_string())?;
            drop(std::fs::remove_file(&local_archive));
            synced = synced.saturating_add(batch_content);
            self.notify_progress(
                conn,
                job,
                group,
                name,
                "back",
                "syncing",
                synced,
                total_needed,
                plan.entries,
                plan.entries,
            );
        }
        self.notify_progress(
            conn,
            job,
            group,
            name,
            "back",
            "applying",
            0,
            total_needed,
            plan.entries,
            plan.entries,
        );
        crate::transfer::apply_dir_modes(&plan.dir_modes).map_err(|err| err.to_string())?;
        crate::transfer::swap_staging(&staging, &self.config.projects_dir, group, name)
            .map_err(|err| err.to_string())?;
        remote_client
            .call(
                "project.transfer.export.finish",
                json!({"transfer_id": transfer_id}),
            )
            .await
            .map_err(|err| format!("remote export finish failed: {err}"))?;
        self.live_local_sessions(&received)?;
        Ok(())
    }

    /// takes a project's sessions from the daemon handing it back: the rows and their logs
    /// land here in `relocating` state. returns each session's id and the state its source
    /// held.
    async fn pull_sessions(
        &self,
        conn: u64,
        job: &str,
        group: &str,
        name: &str,
        remote: &mut sa_client::Client,
    ) -> Result<Vec<(String, SessionState)>, String> {
        let listed = remote
            .call(
                "session.transfer.list",
                json!({"group": group, "name": name}),
            )
            .await
            .map_err(|err| format!("remote session list failed: {err}"))?;
        let moves: Vec<sa_proto::session::SessionMove> =
            serde_json::from_value(listed.get("sessions").cloned().unwrap_or_else(|| json!([])))
                .map_err(|err| format!("bad remote session list: {err}"))?;
        let total = u64::try_from(moves.len()).unwrap_or(u64::MAX);
        let mut out = Vec::new();
        for (index, session) in moves.iter().enumerate() {
            self.notify_progress(
                conn,
                job,
                group,
                name,
                "back",
                "sessions",
                0,
                0,
                u64::try_from(index).unwrap_or(u64::MAX),
                total,
            );
            self.transfer_session_begin(group, name, session)
                .map_err(|err| err.to_string())?;
            let mut from_seq = 0_u64;
            loop {
                let page = remote
                    .call(
                        "session.transfer.events",
                        json!({
                            "session_id": session.id,
                            "from_seq": from_seq,
                            "limit": 500,
                        }),
                    )
                    .await
                    .map_err(|err| format!("remote session events failed: {err}"))?;
                let events: Vec<Event> = serde_json::from_value(
                    page.get("events").cloned().unwrap_or_else(|| json!([])),
                )
                .map_err(|err| format!("bad remote session events: {err}"))?;
                if !events.is_empty() {
                    self.transfer_session_write(&session.id, &events)
                        .map_err(|err| err.to_string())?;
                }
                if !page.get("more").and_then(Value::as_bool).unwrap_or(false) {
                    break;
                }
                from_seq = page
                    .get("next_seq")
                    .and_then(Value::as_u64)
                    .unwrap_or(from_seq);
            }
            out.push((session.id.clone(), session.state));
        }
        self.notify_progress(
            conn, job, group, name, "back", "sessions", 0, 0, total, total,
        );
        Ok(out)
    }

    /// makes the sessions that just arrived live on this daemon.
    fn live_local_sessions(&self, moved: &[(String, SessionState)]) -> Result<(), String> {
        for (id, state) in moved {
            self.transfer_session_finish(id, *state)
                .map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    async fn connect_remote(&self, remote: &RemoteEndpoint) -> Result<sa_client::Client, String> {
        let identity = sa_transport::Identity::load_or_create(&self.config.identity_path)
            .map_err(|err| format!("device identity: {err}"))?;
        let pinned = sa_transport::from_hex(&remote.key)
            .ok_or_else(|| "remote daemon key is not hex".to_owned())?;
        let client = sa_client::Client::connect_tcp(&remote.addr, &identity, &pinned)
            .await
            .map_err(|err| format!("connect to remote daemon: {err}"))?;
        let mut client = client.with_timeout(std::time::Duration::from_secs(
            self.config.turn_timeout_secs.max(60),
        ));
        client
            .handshake("sa-daemon")
            .await
            .map_err(|err| format!("remote handshake: {err}"))?;
        Ok(client)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the progress payload's fields travel together"
    )]
    fn notify_progress(
        &self,
        conn: u64,
        job: &str,
        group: &str,
        name: &str,
        direction: &str,
        phase: &str,
        bytes_done: u64,
        bytes_total: u64,
        files_done: u64,
        files_total: u64,
    ) {
        self.notify(
            conn,
            "project.handover",
            &json!({
                "job_id": job,
                "group": group,
                "name": name,
                "direction": direction,
                "phase": phase,
                "bytes_done": bytes_done,
                "bytes_total": bytes_total,
                "files_done": files_done,
                "files_total": files_total,
            }),
        );
    }

    /// begins an import from another daemon: locks the target and opens a staging archive.
    pub fn transfer_import_begin(&self, group: &str, name: &str) -> Result<String, ManagerError> {
        crate::project::parse_key(&format!("{group}/{name}"))
            .map_err(|err| Self::invalid(err.to_string()))?;
        if self.project_busy(group, name)? > 0 {
            return Err(Self::invalid(format!(
                "project {group}/{name} has a turn in flight"
            )));
        }
        let previous_lock = self.project_lock_reason(group, name);
        self.set_lock_reason(group, name, Some("receiving handover"))?;
        let archive = self.transfer_archive()?;
        let file = std::fs::File::create(&archive)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        let transfer_id = uuid::Uuid::new_v4().to_string();
        self.transfers
            .lock()
            .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?
            .insert(
                transfer_id.clone(),
                TransferJob {
                    kind: TransferKind::Import,
                    archive,
                    group: group.to_owned(),
                    name: name.to_owned(),
                    previous_lock,
                    manifest: Vec::new(),
                },
            );
        Ok(transfer_id)
    }

    /// appends one base64 chunk to an import archive.
    pub fn transfer_import_write(
        &self,
        transfer_id: &str,
        data: &str,
    ) -> Result<u64, ManagerError> {
        let archive = {
            let jobs = self
                .transfers
                .lock()
                .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?;
            let job = jobs
                .get(transfer_id)
                .ok_or_else(|| Self::invalid("unknown transfer"))?;
            if job.kind != TransferKind::Import {
                return Err(Self::invalid("not an import transfer"));
            }
            job.archive.clone()
        };
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data)
            .map_err(|err| Self::invalid(format!("bad transfer data: {err}")))?;
        let mut file = std::fs::OpenOptions::new().append(true).open(&archive)?;
        file.write_all(&bytes)?;
        Ok(std::fs::metadata(&archive)?.len())
    }

    /// finishes an import: applies the archive atomically and unlocks the project.
    pub fn transfer_import_finish(&self, transfer_id: &str) -> Result<(), ManagerError> {
        let job = self
            .transfers
            .lock()
            .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?
            .remove(transfer_id)
            .ok_or_else(|| Self::invalid("unknown transfer"))?;
        if job.kind != TransferKind::Import {
            return Err(Self::invalid("not an import transfer"));
        }
        let applied = crate::transfer::apply_archive(
            &job.archive,
            &self.config.projects_dir,
            &job.group,
            &job.name,
            &crate::transfer::Progress::default(),
            |_| {},
        );
        drop(std::fs::remove_file(&job.archive));
        match applied {
            Ok(_) => {
                self.set_lock_reason(&job.group, &job.name, None)?;
                Ok(())
            }
            Err(err) => {
                drop(self.set_lock_reason(&job.group, &job.name, job.previous_lock.as_deref()));
                Err(Self::invalid(err.to_string()))
            }
        }
    }

    /// aborts an import, restoring the prior lock and removing the archive.
    pub fn transfer_import_abort(&self, transfer_id: &str) -> Result<(), ManagerError> {
        let job = self
            .transfers
            .lock()
            .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?
            .remove(transfer_id)
            .ok_or_else(|| Self::invalid("unknown transfer"))?;
        drop(std::fs::remove_file(&job.archive));
        self.set_lock_reason(&job.group, &job.name, job.previous_lock.as_deref())
    }

    /// begins an export: locks the source, builds a content manifest and returns its stats.
    pub fn transfer_export_begin(
        &self,
        group: &str,
        name: &str,
    ) -> Result<ExportInfo, ManagerError> {
        crate::project::parse_key(&format!("{group}/{name}"))
            .map_err(|err| Self::invalid(err.to_string()))?;
        let source = crate::project::project_path(&self.config.projects_dir, group, name);
        if !source.is_dir() {
            return Err(Self::invalid(format!("no such project: {group}/{name}")));
        }
        if let Some(reason) = self.project_lock_reason(group, name) {
            return Err(Self::invalid(format!(
                "project {group}/{name} is locked: {reason}"
            )));
        }
        if self.project_busy(group, name)? > 0 {
            return Err(Self::invalid(format!(
                "project {group}/{name} has a turn in flight"
            )));
        }
        self.set_lock_reason(group, name, Some("exporting handover"))?;
        let archive = match self.transfer_archive() {
            Ok(path) => path,
            Err(err) => {
                drop(self.set_lock_reason(group, name, None));
                return Err(err);
            }
        };
        let manifest = match crate::transfer::manifest_skeleton(&source) {
            Ok(manifest) => manifest,
            Err(err) => {
                drop(self.set_lock_reason(group, name, None));
                return Err(Self::invalid(err.to_string()));
            }
        };
        let bytes: u64 = manifest.iter().map(|entry| entry.size).sum();
        let entries = u64::try_from(manifest.len()).unwrap_or(u64::MAX);
        let transfer_id = uuid::Uuid::new_v4().to_string();
        self.transfers
            .lock()
            .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?
            .insert(
                transfer_id.clone(),
                TransferJob {
                    kind: TransferKind::Export,
                    archive,
                    group: group.to_owned(),
                    name: name.to_owned(),
                    previous_lock: None,
                    manifest,
                },
            );
        Ok(ExportInfo {
            transfer_id,
            bytes,
            entries,
        })
    }

    /// returns a page of the export manifest, hashing its files lazily so begin stays fast
    /// on large projects.
    pub fn transfer_export_manifest(
        &self,
        transfer_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(Vec<crate::transfer::ManifestEntry>, usize), ManagerError> {
        let mut jobs = self
            .transfers
            .lock()
            .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?;
        let job = jobs
            .get_mut(transfer_id)
            .ok_or_else(|| Self::invalid("unknown transfer"))?;
        if job.kind != TransferKind::Export {
            return Err(Self::invalid("not an export transfer"));
        }
        let total = job.manifest.len();
        let limit = limit.clamp(1, 500);
        let start = offset.min(total);
        let end = start.saturating_add(limit).min(total);
        let mut page: Vec<crate::transfer::ManifestEntry> =
            job.manifest.get(start..end).unwrap_or_default().to_vec();
        let source = crate::project::project_path(&self.config.projects_dir, &job.group, &job.name);
        for entry in &mut page {
            crate::transfer::hash_manifest_entry(&source, entry)
                .map_err(|err| Self::invalid(err.to_string()))?;
        }
        if let Some(slice) = job.manifest.get_mut(start..end) {
            slice.clone_from_slice(&page);
        }
        Ok((page, total))
    }

    /// builds an archive containing only the selected manifest entries and returns its size.
    pub fn transfer_export_select(
        &self,
        transfer_id: &str,
        paths: &[String],
    ) -> Result<u64, ManagerError> {
        let (archive, group, name, selected) = {
            let jobs = self
                .transfers
                .lock()
                .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?;
            let job = jobs
                .get(transfer_id)
                .ok_or_else(|| Self::invalid("unknown transfer"))?;
            if job.kind != TransferKind::Export {
                return Err(Self::invalid("not an export transfer"));
            }
            let wanted: HashSet<&str> = paths.iter().map(String::as_str).collect();
            let selected: Vec<crate::transfer::ManifestEntry> = job
                .manifest
                .iter()
                .filter(|entry| wanted.contains(entry.path.as_str()))
                .cloned()
                .collect();
            (
                job.archive.clone(),
                job.group.clone(),
                job.name.clone(),
                selected,
            )
        };
        let source = crate::project::project_path(&self.config.projects_dir, &group, &name);
        crate::transfer::build_selected_archive(&source, &selected, &archive, |_| {})
            .map_err(|err| Self::invalid(err.to_string()))?;
        Ok(std::fs::metadata(&archive)?.len())
    }

    /// reads one base64 chunk from an export archive at `offset`.
    pub fn transfer_export_read(
        &self,
        transfer_id: &str,
        offset: u64,
    ) -> Result<String, ManagerError> {
        let archive = {
            let jobs = self
                .transfers
                .lock()
                .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?;
            let job = jobs
                .get(transfer_id)
                .ok_or_else(|| Self::invalid("unknown transfer"))?;
            if job.kind != TransferKind::Export {
                return Err(Self::invalid("not an export transfer"));
            }
            job.archive.clone()
        };
        let mut file = std::fs::File::open(&archive)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0_u8; crate::transfer::CHUNK_BYTES];
        let read = file.read(&mut buf)?;
        Ok(base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            buf.get(..read).unwrap_or_default(),
        ))
    }

    /// finishes an export: the remote copy is removed and its sessions retired.
    pub fn transfer_export_finish(&self, transfer_id: &str) -> Result<(), ManagerError> {
        let job = self
            .transfers
            .lock()
            .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?
            .remove(transfer_id)
            .ok_or_else(|| Self::invalid("unknown transfer"))?;
        drop(std::fs::remove_file(&job.archive));
        self.set_lock_reason(&job.group, &job.name, None)?;
        self.delete_project(&job.group, &job.name)
            .map_err(|err| Self::invalid(err.to_string()))?;
        let group_dir = self.config.projects_dir.join(&job.group);
        if std::fs::read_dir(&group_dir)
            .ok()
            .and_then(|mut entries| entries.next())
            .is_none()
        {
            drop(std::fs::remove_dir(&group_dir));
        }
        Ok(())
    }

    /// aborts an export, restoring the source lock to its previous state.
    pub fn transfer_export_abort(&self, transfer_id: &str) -> Result<(), ManagerError> {
        let job = self
            .transfers
            .lock()
            .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?
            .remove(transfer_id)
            .ok_or_else(|| Self::invalid("unknown transfer"))?;
        drop(std::fs::remove_file(&job.archive));
        self.set_lock_reason(&job.group, &job.name, job.previous_lock.as_deref())
    }

    /// aborts every staged transfer for a project, restoring the lock state before it began.
    pub fn transfer_abort_project(&self, group: &str, name: &str) -> Result<(), ManagerError> {
        let jobs: Vec<(String, TransferJob)> = {
            let mut map = self
                .transfers
                .lock()
                .map_err(|err| Self::invalid(format!("transfer lock: {err}")))?;
            let mut removed = Vec::new();
            map.retain(|id, job| {
                if job.group == group && job.name == name {
                    removed.push((id.clone(), job.clone()));
                    false
                } else {
                    true
                }
            });
            removed
        };
        for (_, job) in jobs {
            drop(std::fs::remove_file(&job.archive));
            self.set_lock_reason(&job.group, &job.name, job.previous_lock.as_deref())?;
        }
        self.drop_relocating_sessions(group, name);
        Ok(())
    }

    // ---- sessions travel with their project ---------------------------------

    /// the sessions working in a project, each with where it sits under the project root.
    fn project_sessions(
        &self,
        group: &str,
        name: &str,
    ) -> Result<Vec<(SessionRow, String)>, ManagerError> {
        let root = std::fs::canonicalize(&self.config.projects_dir)
            .unwrap_or_else(|_| self.config.projects_dir.clone());
        let path = crate::project::project_path(&root, group, name);
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let mut out = Vec::new();
        for summary in self.store.list_sessions()? {
            if matches!(
                summary.state,
                SessionState::Deleted | SessionState::Relocated | SessionState::Relocating
            ) {
                continue;
            }
            let cwd =
                std::fs::canonicalize(&summary.cwd).unwrap_or_else(|_| PathBuf::from(&summary.cwd));
            let Ok(rel) = cwd.strip_prefix(&path) else {
                continue;
            };
            let Some(row) = self.store.get_session(&summary.id)? else {
                continue;
            };
            out.push((row, rel.to_string_lossy().into_owned()));
        }
        Ok(out)
    }

    /// the sessions working in a project, described for another daemon: their working
    /// directories are relative to the project root, so the receiver places them under its
    /// own root, which need not be the same path.
    pub fn export_project_sessions(
        &self,
        group: &str,
        name: &str,
    ) -> Result<Vec<sa_proto::session::SessionMove>, ManagerError> {
        Ok(self
            .project_sessions(group, name)?
            .into_iter()
            .map(|(row, cwd_rel)| {
                sa_proto::session::SessionMove::new(
                    row.id,
                    row.title,
                    row.state,
                    cwd_rel,
                    row.model,
                    row.effort,
                    row.created_at,
                    row.updated_at,
                )
            })
            .collect())
    }

    /// one page of a session's log for another daemon carrying it away, with each event's
    /// seq and time intact.
    pub fn transfer_session_events(
        &self,
        session_id: &str,
        from_seq: u64,
        limit: usize,
    ) -> Result<sa_proto::session::SessionTransferEventsResult, ManagerError> {
        if self.store.get_session(session_id)?.is_none() {
            return Err(ManagerError::Rpc(not_found(session_id)));
        }
        let (events, more) = self
            .store
            .events_between(session_id, from_seq, None, limit)?;
        let next_seq = events.last().map_or(from_seq, |event| event.seq);
        Ok(sa_proto::session::SessionTransferEventsResult::new(
            events, more, next_seq,
        ))
    }

    /// receives a session's row: it lands under this daemon's project root in `relocating`
    /// state, so no turn can start on a log that has only half arrived.
    pub fn transfer_session_begin(
        &self,
        group: &str,
        name: &str,
        session: &sa_proto::session::SessionMove,
    ) -> Result<(), ManagerError> {
        let root = std::fs::canonicalize(&self.config.projects_dir)
            .unwrap_or_else(|_| self.config.projects_dir.clone());
        let cwd = crate::project::project_path(&root, group, name).join(&session.cwd_rel);
        let row = SessionRow {
            id: session.id.clone(),
            title: session.title.clone(),
            state: SessionState::Relocating,
            owner_host: self.config.host_fingerprint.clone(),
            owner_epoch: 0,
            cwd: cwd.display().to_string(),
            repo_id: None,
            model: session.model.clone(),
            effort: session.effort.clone(),
            created_at: session.created_at,
            updated_at: session.updated_at,
        };
        self.store.import_session(&row, &[])?;
        Ok(())
    }

    /// appends one page of a received log, keeping the source's seq and times.
    pub fn transfer_session_write(
        &self,
        session_id: &str,
        events: &[Event],
    ) -> Result<(), ManagerError> {
        self.store.import_events(session_id, events)?;
        Ok(())
    }

    /// the log is all here: the session takes the state its source held (a session that
    /// was not in flight arrives ready for turns), and every client is told the set of
    /// sessions changed.
    pub fn transfer_session_finish(
        &self,
        session_id: &str,
        state: SessionState,
    ) -> Result<(), ManagerError> {
        let state = match state {
            SessionState::Relocating | SessionState::Relocated | SessionState::Deleted => {
                SessionState::Active
            }
            other => other,
        };
        self.store.set_session_state(session_id, state)?;
        self.announce_sessions();
        Ok(())
    }

    /// marks sessions as moved to another host: read-only here, and no longer this
    /// daemon's turns to sweep, until they move back.
    pub fn relocate_sessions(&self, ids: &[String]) -> Result<(), ManagerError> {
        for id in ids {
            self.store.set_session_state(id, SessionState::Relocated)?;
            self.append(
                id,
                kinds::SESSION_STATE,
                &json!({"state": "relocated", "reason": "handover"}),
            )?;
        }
        self.announce_sessions();
        Ok(())
    }

    /// deletes the half-received sessions a failed move left behind in a project.
    fn drop_relocating_sessions(&self, group: &str, name: &str) {
        let Ok(sessions) = self.store.list_sessions() else {
            return;
        };
        let root = std::fs::canonicalize(&self.config.projects_dir)
            .unwrap_or_else(|_| self.config.projects_dir.clone());
        let path = crate::project::project_path(&root, group, name);
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        for summary in sessions {
            if summary.state != SessionState::Relocating {
                continue;
            }
            let cwd =
                std::fs::canonicalize(&summary.cwd).unwrap_or_else(|_| PathBuf::from(&summary.cwd));
            if cwd.starts_with(&path) {
                drop(
                    self.store
                        .set_session_state(&summary.id, SessionState::Deleted),
                );
            }
        }
    }

    /// the shell `/term` opens on this daemon's host.
    #[must_use]
    pub fn shell(&self) -> &str {
        &self.config.shell
    }

    /// the effort a session should start on: the level the server itself defaults to,
    /// falling back to [`DEFAULT_EFFORT`] when the endpoint did not say. a turn always
    /// names a level, so no request is left for the model to decide.
    #[must_use]
    pub fn default_effort_for(&self, model: &str) -> String {
        self.served_model(|known| known.id == model)
            .and_then(|known| known.default_effort)
            .unwrap_or_else(|| DEFAULT_EFFORT.to_owned())
    }

    /// the least effort this model offers, for the calls that only need a sentence: a title
    /// or a summary. none when nothing is known, which leaves the server's own default.
    #[must_use]
    pub fn cheapest_effort(&self, model: &str) -> Option<String> {
        self.effort_levels(model).first().cloned()
    }

    /// the reasoning effort values this model accepts, in the endpoint's own order. empty
    /// means the endpoint advertises none, and none is sent.
    #[must_use]
    pub fn effort_levels(&self, model: &str) -> Vec<String> {
        self.served_model(|known| known.id == model)
            .map(|known| known.effort_levels)
            .unwrap_or_default()
    }

    /// the effort to put on a request, always: the session's own choice when the model
    /// accepts it, otherwise the closest level the model does offer, and the choice as it
    /// stands when the endpoint advertises nothing. a request never goes out without one.
    #[must_use]
    pub fn reasoning_effort(&self, model: &str, chosen: Option<&str>) -> String {
        let wanted = chosen.unwrap_or(DEFAULT_EFFORT);
        let levels = self.effort_levels(model);
        // nothing advertised means nothing is known about what the endpoint takes, so the
        // choice is sent as it stands rather than dropped.
        if levels.is_empty() || levels.iter().any(|level| level == wanted) {
            return wanted.to_owned();
        }
        // a stored level the model no longer offers: the nearest it does, so a level the
        // operator asked for is never quietly replaced by no thinking at all.
        nearest_level(&levels, wanted)
    }

    /// changes a session's reasoning effort, recording it in the log.
    pub fn set_effort(&self, id: &str, effort: &str) -> Result<(), ManagerError> {
        let from = self.session_field(id, |row| row.effort.clone())?;
        self.store.set_session_effort(id, effort)?;
        self.append(
            id,
            kinds::MODEL_CHANGED,
            &json!({"from": from, "to": effort}),
        )?;
        Ok(())
    }

    /// changes which model a session runs on, recording it in the log so a replayed
    /// transcript says which model produced which message.
    pub fn set_model(&self, id: &str, model: &str) -> Result<(), ManagerError> {
        let from = self.session_field(id, |row| row.model.clone())?;
        self.store.set_session_model(id, model)?;
        self.append(
            id,
            kinds::MODEL_CHANGED,
            &json!({"from": from, "to": model}),
        )?;
        Ok(())
    }

    /// one field of a session's row, or an error naming the session that is not there.
    fn session_field<T>(
        &self,
        id: &str,
        field: impl FnOnce(&SessionRow) -> T,
    ) -> Result<T, ManagerError> {
        let row = self
            .store
            .get_session(id)?
            .ok_or_else(|| ManagerError::Rpc(not_found(id)))?;
        Ok(field(&row))
    }

    /// the model a session runs on, or the daemon's default when it has not chosen one.
    pub fn session_model(&self, id: &str) -> Result<String, ManagerError> {
        self.session_field(id, |row| row.model.clone())
            .map(|model| model.unwrap_or_else(|| self.default_model()))
    }

    /// every live session summary, with the effort a turn would actually use.
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>, ManagerError> {
        let sessions = self.store.list_sessions()?;
        Ok(self.with_effective_effort(sessions))
    }

    /// every session summary including deleted ones, with the effort a turn would use.
    pub fn list_sessions_including_deleted(&self) -> Result<Vec<SessionSummary>, ManagerError> {
        let sessions = self.store.list_sessions_including_deleted()?;
        Ok(self.with_effective_effort(sessions))
    }

    /// fills in the effort each session would use, so a listing shows what the next turn
    /// would do rather than a blank.
    fn with_effective_effort(&self, mut sessions: Vec<SessionSummary>) -> Vec<SessionSummary> {
        for session in &mut sessions {
            // the effort a turn will actually use, not a blank where none was stored: the
            // turn falls back to the daemon's default model, so the listing has to as well
            // or it reports less than the next turn will do.
            if session.effort.as_deref().unwrap_or_default().is_empty() {
                let model = session
                    .model
                    .clone()
                    .unwrap_or_else(|| self.default_model());
                session.effort = Some(self.default_effort_for(&model));
            }
        }
        sessions
    }

    /// resolves a directory to a real path inside the project root, refusing anything else.
    fn project_dir(&self, cwd: &str) -> Result<PathBuf, ManagerError> {
        let canonical = std::fs::canonicalize(cwd).map_err(|err| {
            ManagerError::Rpc(RpcError::new(code::INVALID_PARAMS, format!("{cwd}: {err}")))
        })?;
        if !canonical.is_dir() {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INVALID_PARAMS,
                format!("not a directory: {cwd}"),
            )));
        }
        let Some(project) = crate::project::containing(&self.config.projects_dir, &canonical)
        else {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INVALID_PARAMS,
                format!(
                    "{cwd} is not a project: projects live under {}",
                    self.config.projects_dir.display()
                ),
            )));
        };
        if let Some(reason) = self.project_lock_reason(&project.group, &project.name) {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INVALID_PARAMS,
                format!("project {} is locked: {reason}", project.key()),
            )));
        }
        Ok(canonical)
    }

    /// the projects root this daemon works under.
    #[must_use]
    pub fn projects_dir(&self) -> &std::path::Path {
        &self.config.projects_dir
    }

    /// every project on this host, grouped and sorted.
    #[must_use]
    pub fn list_projects(&self) -> Vec<crate::project::Project> {
        crate::project::list(&self.config.projects_dir)
    }

    /// every project group on this host, sorted, including empty groups.
    #[must_use]
    pub fn project_groups(&self) -> Vec<String> {
        crate::project::groups(&self.config.projects_dir)
    }

    /// creates a project, cloning `url` when one is given.
    pub fn add_project(
        &self,
        group: &str,
        name: &str,
        url: Option<&str>,
    ) -> Result<crate::project::Project, crate::project::ProjectError> {
        crate::project::create(&self.config.projects_dir, group, name, url)
    }

    /// starts an asynchronous clone into a project, pushing `project.clone`, `.done` and
    /// `.error` notifications to `conn`. returns the job id at once so the client can draw
    /// progress while the fetch runs.
    pub fn start_clone(self: &Arc<Self>, conn: u64, group: &str, name: &str, url: &str) -> String {
        let job_id = uuid::Uuid::new_v4().to_string();
        let manager = Arc::clone(self);
        let job = job_id.clone();
        let group = group.to_owned();
        let name = name.to_owned();
        let url = url.to_owned();
        tokio::task::spawn_blocking(move || {
            let progress = |stage: &str| {
                manager.notify(
                    conn,
                    "project.clone",
                    &json!({
                        "job_id": job,
                        "group": group,
                        "name": name,
                        "url": url,
                        "stage": stage,
                    }),
                );
            };
            match crate::project::create_with_progress(
                &manager.config.projects_dir,
                &group,
                &name,
                Some(&url),
                progress,
            ) {
                Ok(project) => manager.notify(
                    conn,
                    "project.clone.done",
                    &json!({
                        "job_id": job,
                        "key": project.key(),
                        "path": project.path.display().to_string(),
                    }),
                ),
                Err(err) => manager.notify(
                    conn,
                    "project.clone.error",
                    &json!({"job_id": job, "error": err.to_string()}),
                ),
            }
        });
        job_id
    }

    /// starts an asynchronous fetch and fast-forward of a project, pushing
    /// `project.update.done` or `project.update.error` to `conn` when it finishes.
    ///
    /// returns the job id at once so checking into a project does not wait for the remote.
    ///
    /// # Errors
    ///
    /// an invalid or missing project.
    pub fn start_update(
        self: &Arc<Self>,
        conn: u64,
        group: &str,
        name: &str,
    ) -> Result<String, crate::project::ProjectError> {
        crate::project::parse_key(&format!("{group}/{name}"))?;
        let path = crate::project::project_path(&self.config.projects_dir, group, name);
        if !path.is_dir() {
            return Err(crate::project::ProjectError::NotFound(format!(
                "{group}/{name}"
            )));
        }
        if let Some(reason) = self.project_lock_reason(group, name) {
            return Err(crate::project::ProjectError::Sync(format!(
                "project {group}/{name} is locked: {reason}"
            )));
        }
        let job_id = uuid::Uuid::new_v4().to_string();
        let manager = Arc::clone(self);
        let job = job_id.clone();
        tokio::task::spawn_blocking(move || match crate::project::update(&path) {
            Ok(update) => {
                let status = match update {
                    crate::project::Update::NotRepository => json!({"status": "not_repository"}),
                    crate::project::Update::UpToDate => json!({"status": "up_to_date"}),
                    crate::project::Update::Dirty => json!({"status": "dirty"}),
                    crate::project::Update::Diverged => json!({"status": "diverged"}),
                    crate::project::Update::NoUpstream => json!({"status": "no_upstream"}),
                    crate::project::Update::Detached => json!({"status": "detached"}),
                    crate::project::Update::Updated { from, to } => {
                        json!({"status": "updated", "from": from, "to": to})
                    }
                };
                let mut payload = status;
                if let Some(map) = payload.as_object_mut() {
                    map.insert("job_id".to_owned(), json!(job));
                }
                manager.notify(conn, "project.update.done", &payload);
            }
            Err(err) => manager.notify(
                conn,
                "project.update.error",
                &json!({"job_id": job, "error": err.to_string()}),
            ),
        });
        Ok(job_id)
    }

    /// creates an empty project group directory on this host.
    pub fn add_group(&self, group: &str) -> Result<(), crate::project::ProjectError> {
        crate::project::create_group(&self.config.projects_dir, group)
    }

    /// deletes an empty project group directory on this host.
    pub fn delete_group(&self, group: &str) -> Result<(), crate::project::ProjectError> {
        let path = self.config.projects_dir.join(group);
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        let sessions = self.list_sessions().map_err(|err| {
            crate::project::ProjectError::Io(std::io::Error::other(err.to_string()))
        })?;
        let in_use = sessions
            .iter()
            .filter(|session| {
                let cwd = std::fs::canonicalize(&session.cwd)
                    .unwrap_or_else(|_| PathBuf::from(&session.cwd));
                cwd.starts_with(&canonical)
            })
            .count();
        if in_use > 0 {
            return Err(crate::project::ProjectError::InUse(in_use));
        }
        crate::project::delete_group(&self.config.projects_dir, group)
    }

    /// deletes a project directory and retires any sessions that worked in it.
    ///
    /// a session in the project is closed with it, so deleting the project the active tab is
    /// looking at is not refused. a turn in flight still blocks deletion until it stops.
    pub fn delete_project(
        &self,
        group: &str,
        name: &str,
    ) -> Result<(), crate::project::ProjectError> {
        let key = format!("{group}/{name}");
        let root = std::fs::canonicalize(&self.config.projects_dir)
            .unwrap_or_else(|_| self.config.projects_dir.clone());
        let path = crate::project::project_path(&root, group, name);
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let sessions = self.list_sessions().map_err(|err| {
            crate::project::ProjectError::Io(std::io::Error::other(err.to_string()))
        })?;
        let affected: Vec<String> = sessions
            .into_iter()
            .filter(|session| {
                let cwd = std::fs::canonicalize(&session.cwd)
                    .unwrap_or_else(|_| PathBuf::from(&session.cwd));
                cwd.starts_with(&path) && cwd.starts_with(&root)
            })
            .map(|session| session.id)
            .collect();
        if !affected.is_empty() {
            let busy = {
                let inner = self.lock().map_err(|err| {
                    crate::project::ProjectError::Io(std::io::Error::other(err.to_string()))
                })?;
                affected
                    .iter()
                    .filter(|id| inner.turns.contains_key(id.as_str()))
                    .count()
            };
            if busy > 0 {
                return Err(crate::project::ProjectError::InUse(busy));
            }
            for id in affected {
                self.delete_session(&id).map_err(|err| {
                    crate::project::ProjectError::Io(std::io::Error::other(err.to_string()))
                })?;
            }
        }
        crate::project::delete(&self.config.projects_dir, group, name).map_err(|err| match err {
            crate::project::ProjectError::NotFound(_) => {
                crate::project::ProjectError::NotFound(key)
            }
            other => other,
        })
    }

    /// repoints a session at another directory. tools and context follow it from the next
    /// turn, so this is the whole of "change where this tab works".
    pub fn set_cwd(&self, id: &str, cwd: &str) -> Result<String, ManagerError> {
        let canonical = self.project_dir(cwd)?;
        let path = canonical.display().to_string();
        self.store.set_session_cwd(id, &path)?;
        self.append(id, kinds::SESSION_CWD, &json!({"cwd": path}))?;
        // the directory changed, so what applies to it changed too.
        drop(self.announce_context(id, &path));
        Ok(path)
    }

    /// the context roots that apply to a working directory on this daemon.
    fn context_roots(&self, cwd: &std::path::Path) -> Vec<PathBuf> {
        crate::workspace::context_roots_in(cwd, &self.config.projects_dir, &self.config.context_dir)
    }

    /// records which context files a working directory provides. this is the list the model
    /// is given, so it is read from the same place the turn reads it.
    fn announce_context(&self, session_id: &str, cwd: &str) -> Result<(), ManagerError> {
        let groups: Vec<serde_json::Value> =
            crate::workspace::context_listing_in(&self.context_roots(std::path::Path::new(cwd)))
                .into_iter()
                .map(|group| {
                    let files: Vec<serde_json::Value> = group
                        .files
                        .iter()
                        .map(|file| {
                            json!({
                                "path": file.path,
                                "relative": file.relative,
                                "provider": file.provider,
                                "tokens": file.tokens,
                            })
                        })
                        .collect();
                    json!({"root": group.root, "files": files})
                })
                .collect();
        self.append(
            session_id,
            kinds::CONTEXT_LOADED,
            &json!({"cwd": cwd, "groups": groups}),
        )?;
        Ok(())
    }

    /// renames a session and records the change.
    pub fn rename_session(&self, id: &str, title: &str) -> Result<(), ManagerError> {
        self.store.rename_session(id, title)?;
        self.append(id, kinds::SESSION_RENAMED, &json!({"title": title}))?;
        Ok(())
    }

    /// deletes a session, refusing while it has a turn in flight.
    pub fn delete_session(&self, id: &str) -> Result<(), ManagerError> {
        if self.lock()?.turns.contains_key(id) {
            return Err(ManagerError::Rpc(RpcError::new(
                code::SESSION_BUSY,
                format!("session {id} has a turn in flight"),
            )));
        }
        self.store.set_session_state(id, SessionState::Deleted)?;
        self.append(
            id,
            kinds::SESSION_STATE,
            &json!({"state": "deleted", "reason": "session.delete"}),
        )?;
        self.announce_sessions();
        Ok(())
    }

    /// brings a deleted session back, so an old thread can be picked up again. restoring a
    /// session that is already live is not an error.
    pub fn restore_session(&self, id: &str) -> Result<(), ManagerError> {
        let Some(row) = self.store.get_session(id)? else {
            return Err(ManagerError::Rpc(not_found(id)));
        };
        if row.state != SessionState::Deleted {
            return Ok(());
        }
        self.store.set_session_state(id, SessionState::Active)?;
        self.append(
            id,
            kinds::SESSION_STATE,
            &json!({"state": "active", "reason": "session.restore"}),
        )?;
        self.announce_sessions();
        Ok(())
    }

    /// every checkpoint of the session's workspace, newest first.
    pub fn checkpoints(
        &self,
        id: &str,
    ) -> Result<Vec<crate::workspace::CheckpointEntry>, ManagerError> {
        let Some(row) = self.store.get_session(id)? else {
            return Err(ManagerError::Rpc(not_found(id)));
        };
        let workspace = std::path::PathBuf::from(&row.cwd);
        Ok(
            crate::workspace::list_checkpoints(&workspace, &self.config.checkpoint_dir)
                .unwrap_or_default(),
        )
    }

    /// the directory the session works in. the only thing a client needs to run a project's
    /// own tool against it.
    pub fn session_workspace(&self, id: &str) -> Result<PathBuf, ManagerError> {
        let Some(row) = self.store.get_session(id)? else {
            return Err(ManagerError::Rpc(not_found(id)));
        };
        Ok(PathBuf::from(row.cwd))
    }

    /// restores the workspace to a checkpoint and records that it happened, so the transcript
    /// shows the rewind where it occurred rather than leaving the change unexplained.
    pub fn rewind(&self, id: &str, checkpoint: &str) -> Result<usize, ManagerError> {
        let Some(row) = self.store.get_session(id)? else {
            return Err(ManagerError::Rpc(not_found(id)));
        };
        let workspace = std::path::PathBuf::from(&row.cwd);
        // a rewind writes the working tree, so it takes the gate a writing tool takes: two
        // writers to one directory is the thing the gate exists to prevent, and a rewind
        // racing a turn's write would leave the tree holding neither version. it is asked for
        // and not waited on: this call answers a client, and a worker thread parked on a turn
        // that may run for minutes is a worker thread the daemon does not get back.
        let _lock = self
            .gate
            .try_acquire(&workspace)
            .map_err(|err| {
                ManagerError::Rpc(RpcError::new(
                    code::WORKSPACE_UNREACHABLE,
                    format!("{}: {err}", workspace.display()),
                ))
            })?
            .ok_or_else(|| {
                ManagerError::Rpc(RpcError::new(
                    code::SESSION_BUSY,
                    format!(
                        "{} is being written by a turn; rewind when it finishes",
                        workspace.display()
                    ),
                ))
            })?;
        let files = crate::workspace::rewind(&workspace, &self.config.checkpoint_dir, checkpoint)
            .map_err(|err| {
            ManagerError::Rpc(RpcError::new(code::INVALID_PARAMS, err.to_string()))
        })?;
        self.append(
            id,
            kinds::CHECKPOINT,
            &json!({"rewound_to": checkpoint, "files": files}),
        )?;
        Ok(files)
    }

    /// token totals for the session, summed from the log.
    pub fn usage(&self, id: &str) -> Result<Usage, ManagerError> {
        // the endpoint prices nothing, so nothing is claimed: absent, not zero.
        let mut usage = Usage::new(0, 0, 0, None);
        // the whole log, a page at a time. one window of the newest events silently
        // under-reported a session that ran past it.
        let mut from_seq = 0;
        loop {
            let (events, more) = self.store.events_since(id, from_seq, USAGE_PAGE)?;
            let Some(last) = events.last() else { break };
            for event in &events {
                if event.kind != kinds::LLM_COMPLETED {
                    continue;
                }
                let Some(u) = event.payload.get("usage") else {
                    continue;
                };
                usage.prompt_tokens = usage
                    .prompt_tokens
                    .saturating_add(u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0));
                usage.completion_tokens = usage.completion_tokens.saturating_add(
                    u.get("completion_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
                usage.cached_tokens = usage
                    .cached_tokens
                    .saturating_add(u.get("cached_tokens").and_then(Value::as_u64).unwrap_or(0));
            }
            if !more {
                break;
            }
            from_seq = last.seq;
        }
        Ok(usage)
    }

    // ---- attach / replay --------------------------------------------

    /// history for one session. no ownership: every client may read and write the same
    /// session at once, which is what lets several windows show the same tab.
    pub fn attach(
        &self,
        session_id: &str,
        from_seq: u64,
        limit: usize,
    ) -> Result<AttachResult, ManagerError> {
        let Some(row) = self.store.get_session(session_id)? else {
            return Err(ManagerError::Rpc(not_found(session_id)));
        };
        let (events, more) = self.store.events_since(session_id, from_seq, limit)?;
        let next_seq = events.last().map_or(from_seq, |e| e.seq);
        Ok(AttachResult::new(row.summary(), events, more, next_seq))
    }

    /// a page of the session's events, bounded by seq and count.
    pub fn replay(
        &self,
        session_id: &str,
        from_seq: u64,
        to_seq: Option<u64>,
        limit: usize,
    ) -> Result<ReplayResult, ManagerError> {
        let (events, more) = self
            .store
            .events_between(session_id, from_seq, to_seq, limit)?;
        let next_seq = events.last().map_or(from_seq, |e| e.seq);
        Ok(ReplayResult::new(events, more, next_seq))
    }

    /// subscribes a connection to a session's events, returning the subscription id.
    pub fn subscribe(
        &self,
        conn: u64,
        session_id: &str,
        exclude_kinds: Vec<String>,
    ) -> Result<u64, ManagerError> {
        let mut inner = self.lock()?;
        inner.next_sub = inner.next_sub.saturating_add(1);
        let id = inner.next_sub;
        inner.subs.insert(
            id,
            Subscription {
                conn,
                session_id: session_id.to_owned(),
                exclude_kinds,
            },
        );
        Ok(id)
    }

    /// ends a subscription.
    pub fn unsubscribe(&self, id: u64) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.subs.remove(&id);
        }
    }

    // ---- turns ------------------------------------------------------

    /// starts a turn, resuming an interrupted one when asked.
    pub fn start_turn(
        self: &Arc<Self>,
        request: &NewTurn<'_>,
    ) -> Result<TurnStartResult, ManagerError> {
        self.start_turn_queued(request, TurnOrigin::Client)
    }

    fn start_turn_queued(
        self: &Arc<Self>,
        request: &NewTurn<'_>,
        origin: TurnOrigin,
    ) -> Result<TurnStartResult, ManagerError> {
        let session_id = request.session_id;
        let prompt = request.prompt;
        let images = request.images;
        let detach = if request.detach {
            Detach::Detached
        } else {
            Detach::Attached
        };
        let Some(row) = self.store.get_session(session_id)? else {
            return Err(ManagerError::Rpc(not_found(session_id)));
        };
        // `interrupted` is resumable by definition: a turn died with the daemon
        // and the operator may simply carry on.
        if row.state == SessionState::Interrupted {
            self.store
                .set_session_state(session_id, SessionState::Active)?;
            self.append(
                session_id,
                kinds::SESSION_STATE,
                &json!({"state": "active", "reason": "turn resumed after interruption"}),
            )?;
        } else if !row.state.is_writable() {
            return Err(ManagerError::Rpc(RpcError::new(
                code::STALE_OWNER,
                format!(
                    "session {session_id} is {} and cannot take a turn",
                    row.state.as_str()
                ),
            )));
        }

        if let Some((key, reason)) = self.project_lock_for_cwd(&row.cwd) {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INVALID_PARAMS,
                format!("project {key} is locked: {reason}"),
            )));
        }

        let turn_id = uuid::Uuid::new_v4().to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        // the slot is taken under the same lock as the check: a check and an insert in two
        // lock windows let two turns both find the session idle and both start.
        {
            let mut inner = self.lock()?;
            if inner.turns.contains_key(session_id)
                || (origin == TurnOrigin::Client && inner.starting.contains(session_id))
            {
                return Err(ManagerError::Rpc(RpcError::new(
                    code::SESSION_BUSY,
                    format!("session {session_id} already has a turn in flight"),
                )));
            }
            inner.starting.remove(session_id);
            inner.turns.insert(
                session_id.to_owned(),
                RunningTurn {
                    turn_id: turn_id.clone(),
                    cancel: Arc::clone(&cancel),
                    since: crate::store::now_seconds(),
                },
            );
        }

        // the model and effort this turn runs at, decided once so the log records what
        // actually produced each message rather than what the session is set to now.
        let model = row.model.clone().unwrap_or_else(|| self.default_model());
        let effort = self.reasoning_effort(&model, row.effort.as_deref());
        let started = self.append(session_id, kinds::TURN_STARTED, &{
            // absent rather than null when they do not apply: a field that is not set
            // should not be in the log at all.
            let mut payload = json!({
                "turn_id": turn_id,
                "prompt": prompt,
                // kept in the log so the transcript can show the picture inline, and so
                // a replayed session reads the same as the live one.
                "images": images,
                "model": model,
                "effort": effort,
                "detach": detach.is_detached(),
            });
            if let Some(object) = payload.as_object_mut() {
                if let Some(client) = request.client {
                    object.insert("client".to_owned(), json!(client));
                }
                if let Some(resumed_from) = request.resumed_from {
                    object.insert("resumed_from".to_owned(), json!(resumed_from));
                }
                if request.continue_final {
                    object.insert("continue_final".to_owned(), json!(true));
                }
            }
            payload
        });
        let seq = match started {
            Ok(seq) => seq,
            Err(err) => {
                // the slot was taken before the log had the turn in it: give it back.
                if let Ok(mut inner) = self.inner.lock() {
                    inner.turns.remove(session_id);
                }
                return Err(ManagerError::Store(err));
            }
        };

        let manager = Arc::clone(self);
        let session = session_id.to_owned();
        let prompt = prompt.to_owned();
        let images = images.to_vec();
        let turn = turn_id.clone();
        // copied out of the request: the task outlives the borrow it arrived on.
        let continue_final = request.continue_final;
        tokio::spawn(async move {
            manager
                .run_turn(TurnRun {
                    session_id: session,
                    turn_id: turn,
                    started_seq: seq,
                    prompt,
                    images,
                    row,
                    model,
                    effort,
                    cancel,
                    detach,
                    continue_final,
                })
                .await;
        });

        Ok(TurnStartResult::new(turn_id, seq))
    }

    // the turn's inputs are independent, so they travel as one value rather than as a list
    // long enough that adding a field meant changing three places.
    async fn run_turn(self: Arc<Self>, run: TurnRun) {
        let TurnRun {
            session_id,
            turn_id,
            started_seq,
            prompt,
            images,
            row,
            model,
            effort,
            cancel,
            detach,
            continue_final,
        } = run;
        let budget = std::time::Duration::from_secs(self.config.aux_budget_secs.max(1));

        // the workspace is taken per writing tool call, not for the turn: what the gate
        // protects is the working tree, and a model round-trip does not touch it.
        let workspace = PathBuf::from(&row.cwd);

        // an unattended turn never starts without a checkpoint. taken under the gate, so the
        // snapshot is of a tree no other session is halfway through writing.
        if detach.is_detached() {
            let _held = match self.gate.acquire(&workspace).await {
                Ok(guard) => Some(guard),
                Err(err) => {
                    tracing::warn!(%err, "checkpointing without the workspace gate");
                    None
                }
            };
            let seq = self.store.last_seq(&session_id).unwrap_or(0);
            match crate::workspace::checkpoint(
                &workspace,
                &self.config.checkpoint_dir,
                &session_id,
                seq,
            ) {
                Ok(checkpoint) => {
                    drop(self.append(
                        &session_id,
                        kinds::CHECKPOINT,
                        &crate::workspace::checkpoint_payload(&checkpoint),
                    ));
                    drop(crate::workspace::prune_checkpoints(
                        &workspace,
                        &self.config.checkpoint_dir,
                        &session_id,
                        10,
                    ));
                }
                Err(err) => {
                    tracing::warn!(%err, "checkpoint failed");
                    return self.fail_turn(
                        &session_id,
                        &turn_id,
                        started_seq,
                        detach,
                        &format!("checkpoint failed: {err}"),
                    );
                }
            }
        }

        let sink = Arc::new(TurnSink {
            manager: Arc::clone(&self),
            session_id: session_id.clone(),
            cancel: Arc::clone(&cancel),
        });
        let seen = self
            .seen
            .lock()
            .map(|mut seen| seen.entry(session_id.clone()).or_default().clone())
            .unwrap_or_default();
        let tools: Arc<dyn ToolExecutor> = Arc::new(GatedTools::new(
            ToolRegistry::with_hubs_and_seen(
                PathBuf::from(&row.cwd),
                seen,
                Arc::clone(&self.config.mcp),
                Arc::clone(&self.config.lsp),
            )
            .with_web(
                self.config.web_search_endpoint.clone(),
                if self.config.web_allow_local_fetch {
                    crate::web::LocalNetwork::Allowed
                } else {
                    crate::web::LocalNetwork::Denied
                },
            )
            .with_git_env(self.key_env_for(&workspace)),
            Arc::clone(&self.gate),
            workspace.clone(),
            std::time::Duration::from_secs(self.config.tool_timeout_secs.max(1)),
        ));

        // compaction is checked before the turn, and only ever appends.
        match tokio::time::timeout(budget, self.maybe_compact(&session_id, &model)).await {
            Ok(Err(err)) => tracing::warn!(%err, "compaction skipped"),
            Err(_) => tracing::warn!(%session_id, "compaction timed out"),
            Ok(Ok(_)) => {}
        }

        let agent = Agent::new(Arc::clone(&self.config.provider), tools, sink);
        let all = self
            .store
            .events_tail(&session_id, VIEW_EVENTS)
            .unwrap_or_default();
        let (history, compaction_summary) = match self.last_compaction(&session_id) {
            Some((to_seq, state)) => (
                all.iter().filter(|e| e.seq > to_seq).cloned().collect(),
                state.message(),
            ),
            None => (all, None),
        };

        let request = TurnRequest {
            turn_id: turn_id.clone(),
            prompt,
            model: model.clone(),
            workspace: crate::project::containing(&self.config.projects_dir, &workspace)
                .map_or_else(|| workspace.display().to_string(), |project| project.key()),
            history,
            compaction_summary,
            // the daemon's own cwd belongs to no session, so only the project's context
            // roots are searched.
            context: crate::workspace::context_for_roots(&self.context_roots(&workspace)),
            images,
            max_tokens: self.config.max_tokens,
            // the value recorded with the turn, so the log and the request agree.
            reasoning_effort: Some(effort),
            continue_final,
            spill_dir: Some(self.config.spill_dir.clone()),
        };

        // a stalled model stream must not hang the session forever.
        let Ok(outcome) = tokio::time::timeout(
            std::time::Duration::from_secs(self.config.turn_timeout_secs.max(1)),
            agent.run_turn(request),
        )
        .await
        else {
            // the agent's future is gone, so closing the call it was waiting on is ours.
            return self.fail_turn(
                &session_id,
                &turn_id,
                started_seq,
                detach,
                &format!("timeout after {}s", self.config.turn_timeout_secs),
            );
        };

        match outcome {
            Ok(outcome) => {
                let mut payload = json!({
                    "turn_id": turn_id,
                    "finish_reason": outcome.finish_reason,
                    "usage": {
                        "prompt_tokens": outcome.usage.prompt_tokens,
                        "completion_tokens": outcome.usage.completion_tokens,
                        "cached_tokens": outcome.usage.cached_tokens,
                    },
                    // what the model's view costs now, against the window it has. the
                    // figure is the prompt the endpoint counted, not an estimate.
                    "context": {
                        "tokens": self.context_used(&session_id),
                    },
                });
                // a window the endpoint never advertised is absent, not null: a client
                // that reads null shows a limit it was never told.
                if let Some(limit) = self.context_limit(&model) {
                    if let Some(context) = payload.get_mut("context").and_then(Value::as_object_mut)
                    {
                        context.insert("limit".to_owned(), json!(limit));
                    }
                }
                drop(self.append(&session_id, kinds::TURN_COMPLETED, &payload));
                // a queued follow-up continues the session as its next turn.
                self.continue_with_follow_up(&session_id, detach, TurnEnd::Completed);
            }
            Err(err) => {
                self.fail_turn(&session_id, &turn_id, started_seq, detach, &err.to_string());
            }
        }
    }

    /// ends a turn that did not finish: says why, closes any call it left open, and lets the
    /// session move on.
    ///
    /// one helper because there are three ways to get here — a checkpoint nothing could be
    /// written to, a turn past its budget, and a turn that failed — and the sequence written
    /// out three times is the sequence that drifts.
    fn fail_turn(
        self: &Arc<Self>,
        session_id: &str,
        turn_id: &str,
        started_seq: u64,
        detach: Detach,
        cause: &str,
    ) {
        // a turn abandoned mid-call announced a call it never closed: every request gets
        // exactly one terminal event, or a replay shows a call that never ended.
        self.close_pending_calls(session_id, started_seq, turn_id, cause);
        drop(self.append(
            session_id,
            kinds::TURN_INTERRUPTED,
            &json!({"turn_id": turn_id, "cause": cause}),
        ));
        self.continue_with_follow_up(session_id, detach, TurnEnd::Interrupted);
    }

    /// hands a message to the turn that is already running, rather than refusing it.
    pub fn steer(&self, session_id: &str, prompt: &str) -> Result<(), ManagerError> {
        self.enqueue(session_id, prompt, QueueKind::Steering)
    }

    /// queues a message for after the running turn finishes.
    pub fn follow_up(&self, session_id: &str, prompt: &str) -> Result<(), ManagerError> {
        self.enqueue(session_id, prompt, QueueKind::FollowUp)
    }

    fn enqueue(
        &self,
        session_id: &str,
        prompt: &str,
        queue_kind: QueueKind,
    ) -> Result<(), ManagerError> {
        let state = {
            let mut inner = self.lock()?;
            if !inner.turns.contains_key(session_id) {
                return Err(ManagerError::Rpc(RpcError::new(
                    // the code is the protocol's, not this function's: an idle session is not found
                    // as far as a steer is concerned, and a client resets what it thought was
                    // running on it.
                    code::SESSION_NOT_FOUND,
                    format!("session {session_id} has no turn to steer"),
                )));
            }
            let queue = inner.queues.entry(session_id.to_owned()).or_default();
            match queue_kind {
                QueueKind::Steering => queue.steering.push(prompt.to_owned()),
                QueueKind::FollowUp => queue.follow_up.push(prompt.to_owned()),
            }
            queue.state()
        };
        self.append(session_id, kinds::TURN_QUEUED, &json!(state))?;
        Ok(())
    }

    /// takes back everything queued, so a client can put it back in the editor.
    pub fn dequeue(&self, session_id: &str) -> Result<sa_proto::session::QueueState, ManagerError> {
        let taken = {
            let mut inner = self.lock()?;
            inner.queues.remove(session_id).map(|queue| queue.state())
        };
        // nothing queued is not a change, so it writes nothing: that is what an escape at an
        // idle prompt does, and it used to append an event nobody asked for.
        let Some(taken) = taken else {
            return Ok(sa_proto::session::QueueState::default());
        };
        if !taken.steering.is_empty() || !taken.follow_up.is_empty() {
            // the caller gets what was taken; the log records the queue as it now is, which
            // is empty. recording the taken text said the queue still held it.
            self.append(
                session_id,
                kinds::TURN_QUEUED,
                &json!(sa_proto::session::QueueState::default()),
            )?;
        }
        Ok(taken)
    }

    /// takes one queued message back out, so a client can edit it or drop it.
    ///
    /// `queue` names which of the two the index refers to. an index past the end is not an
    /// error: a message may have been delivered between the client drawing it and the
    /// click landing, and the caller only wanted it gone.
    pub fn drop_queued(
        &self,
        session_id: &str,
        queue: &str,
        index: usize,
    ) -> Result<sa_proto::session::QueueState, ManagerError> {
        // the name is checked before anything is looked up: a wrong one is a client bug,
        // whether or not this session happens to have anything queued.
        if !matches!(queue, "steering" | "follow_up") {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INVALID_PARAMS,
                format!("unknown queue: {queue}"),
            )));
        }
        let state = {
            let mut inner = self.lock()?;
            let Some(queued) = inner.queues.get_mut(session_id) else {
                return Ok(sa_proto::session::QueueState::default());
            };
            let list = if queue == "steering" {
                &mut queued.steering
            } else {
                &mut queued.follow_up
            };
            if index < list.len() {
                list.remove(index);
            }
            queued.state()
        };
        self.append(session_id, kinds::TURN_QUEUED, &json!(state))?;
        Ok(state)
    }

    /// one steering message, so a redirect lands between round-trips rather than as a batch.
    fn take_steering(&self, session_id: &str) -> Option<String> {
        let (prompt, state) = {
            let mut inner = self.lock().ok()?;
            let queue = inner.queues.get_mut(session_id)?;
            if queue.steering.is_empty() {
                return None;
            }
            let prompt = queue.steering.remove(0);
            (prompt, queue.state())
        };
        // the delivery is the record: a replay puts the message in the transcript at the
        // point the model actually saw it, not at the point it was typed.
        drop(self.append(session_id, kinds::TURN_STEERED, &json!({"prompt": prompt})));
        drop(self.append(session_id, kinds::TURN_QUEUED, &json!(state)));
        Some(prompt)
    }

    /// removes the finished turn and hands back the next queued message.
    fn settle_turn(&self, session_id: &str) -> Option<String> {
        let (next, state) = {
            let mut inner = self.lock().ok()?;
            inner.turns.remove(session_id);
            let mut next = None;
            let (state, empty) = if let Some(queue) = inner.queues.get_mut(session_id) {
                // anything still queued when the turn ends has not reached the model yet. it
                // becomes the next turn rather than sitting there forever: steering first,
                // because it was typed first.
                if !queue.steering.is_empty() {
                    next = Some(queue.steering.remove(0));
                } else if !queue.follow_up.is_empty() {
                    next = Some(queue.follow_up.remove(0));
                }
                let state = queue.state();
                let empty = queue.steering.is_empty() && queue.follow_up.is_empty();
                (Some(state), empty)
            } else {
                (None, false)
            };
            if empty {
                inner.queues.remove(session_id);
            }
            if next.is_some() {
                inner.starting.insert(session_id.to_owned());
            }
            (next, state)
        };
        // taking the message out is a queue change like any other, and the view only learns
        // about the queue from this event: without it a delivered message stays on screen as
        // though it were still waiting.
        if let Some(state) = state {
            drop(self.append(session_id, kinds::TURN_QUEUED, &json!(state)));
        }
        next
    }

    /// ends the turn, and runs whatever is still queued as the session's next one.
    ///
    /// `completed` says whether the turn actually finished. a cancel, a timeout or a failed
    /// checkpoint is not a reason to press on with a goal, so a nudge is only queued after a
    /// turn that ran to its own end.
    fn continue_with_follow_up(self: &Arc<Self>, session_id: &str, detach: Detach, end: TurnEnd) {
        if end == TurnEnd::Completed {
            if let Some(nudge) = self.nudge_goal(session_id) {
                drop(self.enqueue(session_id, &nudge, QueueKind::FollowUp));
            }
        }
        if let Some(prompt) = self.settle_turn(session_id) {
            let turn = NewTurn {
                detach: detach.is_detached(),
                ..NewTurn::new(session_id, &prompt)
            };
            if let Err(err) = self.start_turn_queued(&turn, TurnOrigin::Queue) {
                tracing::warn!(%err, %session_id, "queued message could not start a turn");
                if let Ok(mut inner) = self.lock() {
                    inner.starting.remove(session_id);
                }
            }
        }
    }

    /// asks the running turn, if any, to stop.
    pub fn cancel_turn(&self, session_id: &str) -> Result<(), ManagerError> {
        let inner = self.lock()?;
        let Some(turn) = inner.turns.get(session_id) else {
            return Ok(());
        };
        turn.cancel.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// what the session is doing now: its running turn and since when.
    pub fn turn_status(&self, session_id: &str) -> TurnStatus {
        let running = self.lock().ok().and_then(|inner| {
            inner
                .turns
                .get(session_id)
                .map(|turn| (turn.turn_id.clone(), turn.since))
        });
        let starting = self
            .lock()
            .is_ok_and(|inner| inner.starting.contains(session_id));
        let state = if running.is_some() || starting {
            "running"
        } else {
            "idle"
        };
        let since = running
            .as_ref()
            .map_or_else(crate::store::now_seconds, |(_, since)| *since);
        TurnStatus::new(running.map(|(turn_id, _)| turn_id), state, since)
    }

    // ---- goals ------------------------------------------------------

    /// a goal that has not converged in this many nudges is not going to. the loop stops and
    /// says so rather than spending the rest of the session circling the same wall.
    pub const GOAL_MAX_NUDGES: u32 = 20;

    /// how far back the loop looks for a green gate. a gate older than this ran before work
    /// that has since changed, so it says nothing about the tree as it stands.
    const GATE_WINDOW: usize = 500;

    /// the goal loop's state, derived from the log rather than held beside it: the last thing
    /// that was asked for, and whatever ended it afterwards.
    pub fn goal_status(&self, session_id: &str) -> Result<GoalStatus, ManagerError> {
        let Some(set) = self
            .store
            .last_event_of_kind(session_id, &[kinds::GOAL_SET])?
        else {
            return Ok(GoalStatus::default());
        };
        let done = self
            .store
            .last_event_of_kind(session_id, &[kinds::GOAL_DONE])?;
        let stopped = self
            .store
            .last_event_of_kind(session_id, &[kinds::GOAL_STOPPED])?;
        let nudged = self
            .store
            .last_event_of_kind(session_id, &[kinds::GOAL_NUDGED])?;

        // only an event newer than the goal itself belongs to it; one from a goal that was
        // already closed is history, not state.
        let after = |event: &Option<Event>| event.as_ref().is_some_and(|event| event.seq > set.seq);
        let mut status = GoalStatus {
            active: !after(&done) && !after(&stopped),
            text: set
                .payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            max_iterations: u32::try_from(
                set.payload
                    .get("max_iterations")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| u64::from(Self::GOAL_MAX_NUDGES)),
            )
            .unwrap_or(Self::GOAL_MAX_NUDGES),
            ..GoalStatus::default()
        };
        if let Some(nudge) = nudged.as_ref().filter(|event| event.seq > set.seq) {
            let spent = nudge
                .payload
                .get("iteration")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            status.iterations = u32::try_from(spent).unwrap_or(u32::MAX);
        }
        if let Some(done) = done.as_ref().filter(|event| event.seq > set.seq) {
            status.summary = done
                .payload
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        Ok(status)
    }

    /// asks a session to keep working until `goal_done`. nothing is started here: the caller
    /// opens the turn, and the loop only ever continues a turn that ended on its own.
    pub fn set_goal(
        &self,
        session_id: &str,
        text: &str,
        max_iterations: u32,
    ) -> Result<GoalStatus, ManagerError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INVALID_PARAMS,
                "a goal needs text",
            )));
        }
        self.append(
            session_id,
            kinds::GOAL_SET,
            &json!({"text": text, "max_iterations": max_iterations.max(1)}),
        )?;
        self.goal_status(session_id)
    }

    /// closes the loop. the reason is recorded so the log says who ended it.
    pub fn stop_goal(&self, session_id: &str, reason: &str) -> Result<GoalStatus, ManagerError> {
        self.append(session_id, kinds::GOAL_STOPPED, &json!({"reason": reason}))?;
        self.goal_status(session_id)
    }

    /// queues the next nudge for an open goal and hands back its text. the count comes from
    /// the log, so a nudge that was already spent is never spent twice, even across a restart.
    fn nudge_goal(&self, session_id: &str) -> Option<String> {
        let status = self.goal_status(session_id).ok()?;
        // a goal the agent closed on its own stays closed only when this workspace has a gate
        // that has not passed since: claiming done on a tree nothing has checked is the
        // failure the loop exists to catch, and a workspace with no gate has nothing to check.
        let owed = self.config.gate.is_some()
            && !status.active
            && status.summary.is_some()
            && !self.gate_is_green(session_id);
        if !status.active && !owed {
            return None;
        }
        if status.iterations >= status.max_iterations {
            drop(self.append(
                session_id,
                kinds::GOAL_STOPPED,
                &json!({"reason": "exhausted"}),
            ));
            return None;
        }
        let iteration = status.iterations.saturating_add(1);
        self.append(
            session_id,
            kinds::GOAL_NUDGED,
            &json!({"iteration": iteration, "max_iterations": status.max_iterations}),
        )
        .ok()?;
        let gate = self.config.gate.as_ref();
        Some(match gate {
            Some(gate) if owed => gate_text(gate, &status.text, iteration, status.max_iterations),
            _ => nudge_text(gate, &status.text, iteration, status.max_iterations),
        })
    }

    /// whether the workspace gate ran green since the goal was set. the gate prints its own
    /// success line and the transcript is where that line lives, so the loop reads the log
    /// rather than keeping a flag that could disagree with it.
    fn gate_is_green(&self, session_id: &str) -> bool {
        let Some(gate) = self.config.gate.as_ref() else {
            // no gate, nothing to prove.
            return true;
        };
        let Ok(Some(set)) = self
            .store
            .last_event_of_kind(session_id, &[kinds::GOAL_SET])
        else {
            return false;
        };
        let Ok(events) = self.store.events_tail(session_id, Self::GATE_WINDOW) else {
            return false;
        };
        events.iter().any(|event| {
            event.seq > set.seq
                && event.kind == kinds::TOOL_COMPLETED
                && event.payload.get("exit_code").and_then(Value::as_i64) == Some(0)
                && event
                    .payload
                    .get("output")
                    .and_then(Value::as_str)
                    .is_some_and(|output| output.contains(&gate.ok_line))
        })
    }

    // ---- compaction --------------------------------------------------

    /// the size of the model's view as the provider last reported it. this is the prompt
    /// the endpoint actually counted, not an estimate of the log's bytes.
    #[must_use]
    pub fn context_used(&self, session_id: &str) -> Option<u64> {
        self.store
            .last_event_of_kind(session_id, &[kinds::LLM_COMPLETED])
            .ok()
            .flatten()
            .and_then(|event| {
                event
                    .payload
                    .get("usage")
                    .and_then(|usage| usage.get("prompt_tokens"))
                    .and_then(Value::as_u64)
            })
    }

    /// the summary state the last compaction left, and the sequence it reached.
    fn last_compaction(&self, session_id: &str) -> Option<(u64, SummaryState)> {
        let event = self
            .store
            .last_event_of_kind(session_id, &[kinds::COMPACTION_APPLIED])
            .ok()
            .flatten()?;
        let to_seq = event
            .payload
            .get("to_seq")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let list = |key: &str| -> Vec<String> {
            event
                .payload
                .get(key)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        let state = SummaryState {
            summary: event
                .payload
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            read_files: list("read_files"),
            modified_files: list("modified_files"),
        };
        Some((to_seq, state))
    }

    /// the model's view of a session as a rig conversation: the last compaction's summary
    /// entry, then the messages the events since it build. `starts` is the event seq each
    /// message starts at, aligned with the conversation's entries.
    fn model_view(
        &self,
        session_id: &str,
    ) -> Result<(Conversation, Vec<u64>, SummaryState, u64), ManagerError> {
        let events = self.store.events_tail(session_id, VIEW_EVENTS)?;
        let last_seq = events.last().map_or(0, |event| event.seq);
        let (compacted_to, state) = self
            .last_compaction(session_id)
            .unwrap_or_else(|| (0, SummaryState::default()));
        let mut conversation = Conversation::new();
        let mut starts = Vec::new();
        if let Some(message) = state.message() {
            conversation.push(Entry::new(message::user(message)).by(summary_author()));
            starts.push(compacted_to.saturating_add(1));
        }
        let kept: Vec<Event> = events
            .into_iter()
            .filter(|event| event.seq > compacted_to)
            .collect();
        for built in crate::agent::messages_from_events(&kept, None)? {
            conversation.push(built.message);
            starts.push(built.start_seq);
        }
        Ok((conversation, starts, state, last_seq))
    }

    /// estimates the token cost of the model's view, for the case where the endpoint has not
    /// counted a prompt yet: what the view carries now, a compaction's summary included.
    #[must_use]
    pub fn estimate_tokens(&self, session_id: &str) -> u64 {
        let Ok((conversation, ..)) = self.model_view(session_id) else {
            return 0;
        };
        rig_memory::estimate_tokens(conversation.messages())
    }

    /// the model spec for a model, from what the endpoint advertised: compaction measures
    /// against its input limit.
    fn model_spec(&self, model: &str) -> Option<ModelSpec> {
        let limit = self.context_limit(model)?;
        let window = u32::try_from(limit).unwrap_or(u32::MAX);
        let provider = ProviderId::declare("openai").ok()?;
        Some(
            ModelSpec::new(provider, model)
                .with_context_window(window)
                .with_max_output_tokens(32_000),
        )
    }

    /// summarises the older messages when the session approaches the model's input limit, to
    /// rig-memory's pi-derived policy.
    ///
    /// the log keeps every original event; only the model's view changes.
    pub async fn maybe_compact(
        &self,
        session_id: &str,
        model: &str,
    ) -> Result<Option<String>, ManagerError> {
        let Some(spec) = self.model_spec(model) else {
            return Ok(None);
        };
        let limit = self.context_limit(model).unwrap_or(0);
        let settings = compaction_settings(limit);
        let (mut conversation, starts, state, last_seq) = self.model_view(session_id)?;
        let compacted_to = self
            .last_compaction(session_id)
            .map_or(0, |(to_seq, _)| to_seq);

        // folding cannot make one message smaller, so a message larger than the whole window
        // is the case compaction cannot rescue. the caller is told rather than sending a
        // prompt the endpoint will reject.
        let counter = rig_memory::HeuristicTokenCounter::default();
        for message in conversation.messages() {
            let cost = counter.count(message) as u64;
            if cost > limit {
                return Err(ManagerError::Rpc(RpcError::new(
                    code::CONTEXT_EXHAUSTED,
                    format!(
                        "one turn needs {cost} tokens and this model's window is {limit}; \
                         compacting cannot make it fit"
                    ),
                )));
            }
        }

        // the provider's own count of the prompt it was sent is the only figure that
        // measures the model's view; an estimate stands in only where the endpoint has not
        // counted one yet.
        let before = self
            .context_used(session_id)
            .unwrap_or_else(|| self.estimate_tokens(session_id));
        if !settings.should_compact(before, limit) {
            return Ok(None);
        }

        let Some(prepared) = prepare_compaction(&conversation, settings.keep_recent_tokens, false)
        else {
            return Ok(None);
        };

        // where the kept tail starts, in events: the kept message's start seq. an empty
        // replaces tail means every message was folded.
        let kept = prepared.replaces.len();
        let to_seq = if kept < conversation.messages().len() {
            let Some(&start) = starts.get(kept) else {
                return Ok(None);
            };
            if kept == 0 || start == 0 {
                // the summary entry itself is the first kept message: nothing new to fold.
                return Ok(None);
            }
            start.saturating_sub(1)
        } else {
            last_seq
        };
        if to_seq <= compacted_to {
            return Ok(None);
        }

        // the summary is an ordinary model call: the request rig-memory built, a system
        // preamble and one user prompt, answered unary by the rig model.
        let request = match summary_request(
            &prepared.to_summarize,
            (prepared.previous.as_ref(), ""),
            &spec,
            None,
        ) {
            Ok(request) => request,
            Err(err) => {
                tracing::warn!(%err, "compaction request refused by the model spec");
                return Ok(None);
            }
        };
        let response = self
            .config
            .provider
            .model(model)
            .map_err(ManagerError::Llm)?
            .call(request)
            .await
            .map_err(|err| ManagerError::Llm(crate::llm::LlmError::Stream(err.to_string())))?;
        let summary = match summary_text(&response, "Summarization") {
            Ok(summary) => summary,
            Err(err) => {
                tracing::debug!(%err, "compaction summary discarded");
                return Ok(None);
            }
        };
        let mut summary = summary;
        let mut usage = Usage::new(
            response.usage.input_tokens.unwrap_or(0),
            response.usage.output_tokens.unwrap_or(0),
            response.usage.cached_input_tokens.unwrap_or(0),
            None,
        );
        if !prepared.turn_prefix.is_empty() {
            let prefix_request = match turn_prefix_request(&prepared.turn_prefix, "", &spec, None) {
                Ok(request) => request,
                Err(err) => {
                    tracing::warn!(%err, "compaction prefix request refused by the model spec");
                    return Ok(None);
                }
            };
            let prefix_response = self
                .config
                .provider
                .model(model)
                .map_err(ManagerError::Llm)?
                .call(prefix_request)
                .await
                .map_err(|err| ManagerError::Llm(crate::llm::LlmError::Stream(err.to_string())))?;
            let prefix = match summary_text(&prefix_response, "Turn prefix summarization") {
                Ok(prefix) => prefix,
                Err(err) => {
                    tracing::debug!(%err, "compaction prefix summary discarded");
                    return Ok(None);
                }
            };
            summary = merge_split_turn(&summary, &prefix);
            usage = Usage::new(
                usage
                    .prompt_tokens
                    .saturating_add(prefix_response.usage.input_tokens.unwrap_or(0)),
                usage
                    .completion_tokens
                    .saturating_add(prefix_response.usage.output_tokens.unwrap_or(0)),
                usage
                    .cached_tokens
                    .saturating_add(prefix_response.usage.cached_input_tokens.unwrap_or(0)),
                None,
            );
        }

        let mut next = state;
        next.summary = summary.clone();
        next.read_files = prepared.files.read_files.clone();
        next.modified_files = prepared.files.modified_files.clone();
        let _ = apply_summary(&mut conversation, &prepared.replaces, &next);
        let after = estimate_tokens(conversation.messages());

        self.append(
            session_id,
            kinds::COMPACTION_APPLIED,
            &json!({
                "from_seq": compacted_to.saturating_add(1),
                "to_seq": to_seq,
                "summary": summary,
                "read_files": next.read_files,
                "modified_files": next.modified_files,
                "tokens_before": before,
                "tokens_after": after,
                "trigger": "auto",
                "usage": usage,
            }),
        )?;

        Ok(Some(summary))
    }

    /// re-drives the most recent interrupted turn.
    pub fn resume_turn(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<TurnStartResult, ManagerError> {
        let last = self.store.last_event_of_kind(
            session_id,
            &[
                kinds::TURN_INTERRUPTED,
                kinds::TURN_COMPLETED,
                kinds::TURN_STARTED,
            ],
        )?;
        let Some(last) = last else {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INVALID_PARAMS,
                format!("session {session_id} has no turn to resume"),
            )));
        };
        if last.kind != kinds::TURN_INTERRUPTED {
            return Err(ManagerError::Rpc(RpcError::new(
                code::INVALID_PARAMS,
                format!("session {session_id} has no interrupted turn"),
            )));
        }
        let resumed_from = last
            .payload
            .get("turn_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // what the turn was asked to do, read from the turn's own opening event: an
        // interrupted turn records why it died, not what it was doing, so reading the prompt
        // off the interruption resumed every turn with the literal word "continue".
        let (prompt, images) = self
            .turn_opening(session_id, &resumed_from)
            .unwrap_or_else(|| ("continue".to_owned(), Vec::new()));

        self.store
            .set_session_state(session_id, SessionState::Active)?;
        // an interrupted turn is redriven by the daemon, not by the client that was watching
        // it, so the log records where it resumed from and no client.
        self.start_turn(&NewTurn {
            detach: true,
            resumed_from: Some(&resumed_from),
            images: &images,
            ..NewTurn::new(session_id, &prompt)
        })
    }

    /// the prompt and images a turn was opened with, read back from its own `turn.started`.
    fn turn_opening(
        &self,
        session_id: &str,
        turn_id: &str,
    ) -> Option<(String, Vec<sa_proto::session::ImageAttachment>)> {
        let events = self.store.events_tail(session_id, VIEW_EVENTS).ok()?;
        let opening = events.iter().rev().find(|event| {
            event.kind == kinds::TURN_STARTED
                && event.payload.get("turn_id").and_then(Value::as_str) == Some(turn_id)
        })?;
        let prompt = opening
            .payload
            .get("prompt")
            .and_then(Value::as_str)?
            .to_owned();
        let images = opening
            .payload
            .get("images")
            .cloned()
            .map_or_else(Vec::new, |value| {
                serde_json::from_value(value).unwrap_or_default()
            });
        Some((prompt, images))
    }

    // ---- recovery ----------------------------------------------------

    /// appends `tool.failed` for every call the turn announced and never closed, so a turn
    /// abandoned mid-call still pairs every request with a terminal event.
    fn close_pending_calls(&self, session_id: &str, after_seq: u64, turn_id: &str, reason: &str) {
        let Ok(pending) = self.store.unmatched_tool_calls(session_id, after_seq) else {
            return;
        };
        for call_id in pending {
            drop(self.append(
                session_id,
                kinds::TOOL_FAILED,
                &json!({
                    "turn_id": turn_id,
                    "call_id": call_id,
                    "error": reason,
                    "class": "interrupted",
                }),
            ));
        }
    }

    /// appends a terminal event for every turn that died with the daemon.
    pub fn recover(&self) -> Result<usize, ManagerError> {
        let open = self.store.open_turns()?;
        let count = open.len();
        for turn in open {
            for call_id in &turn.pending_calls {
                self.append(
                    &turn.session_id,
                    kinds::TOOL_FAILED,
                    &json!({
                        "turn_id": turn.turn_id,
                        "call_id": call_id,
                        "error": "daemon restarted mid-call",
                        "class": "interrupted",
                    }),
                )?;
            }
            self.append(
                &turn.session_id,
                kinds::TURN_INTERRUPTED,
                &json!({
                    "turn_id": turn.turn_id,
                    "cause": "daemon_restart",
                    "pending_call_id": turn.pending_calls.first(),
                }),
            )?;
            self.store
                .set_session_state(&turn.session_id, SessionState::Interrupted)?;
        }
        Ok(count)
    }
}

struct TurnSink {
    manager: Arc<Manager>,
    session_id: String,
    cancel: Arc<AtomicBool>,
}

impl EventSink for TurnSink {
    fn append(&self, kind: &str, payload: &Value) -> Result<u64, StoreError> {
        self.manager.append(&self.session_id, kind, payload)
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn take_steering(&self) -> Option<String> {
        self.manager.take_steering(&self.session_id)
    }
}

/// the sentence that tells the model what counts as finished: this workspace's own gate when
/// it has one, and the project's own checks when it does not. a command named by this build
/// would be one the model cannot run in someone else's repository.
fn finished_by(gate: Option<&Gate>) -> String {
    gate.map_or_else(
        || "after the project's own checks pass".to_owned(),
        |gate| format!("after `{}` ends with `{}`", gate.command, gate.ok_line),
    )
}

/// what the loop says when the agent has stopped without finishing. the first nudge is plain;
/// later ones carry the count, name the failure mode, and say when the loop gives up.
fn nudge_text(gate: Option<&Gate>, goal: &str, iteration: u32, max: u32) -> String {
    let mut out = String::new();
    if iteration > 1 {
        write!(out, "Nudge {iteration} of {max}. ").unwrap_or(());
    }
    write!(out, "Keep working on the goal: {goal}\n\n").unwrap_or(());
    writeln!(
        out,
        "Do not report exploratory progress (\"investigated\", \"explored as far as \
         possible\") as an outcome. Either keep working toward the goal, or -- when it is \
         genuinely solved -- call the goal_done tool with a one-line summary of the result, \
         {}. If a blocker makes the goal impossible, call goal_done and say exactly what \
         blocks it.",
        finished_by(gate)
    )
    .unwrap_or(());
    if iteration > 1 {
        out.push_str(
            "If the same approach has already failed, change it rather than repeating it.\n",
        );
    }
    if max.saturating_sub(iteration) <= 2 {
        writeln!(
            out,
            "The loop stops after {max} nudges; this is one of the last."
        )
        .unwrap_or(());
    }
    out
}

/// what the loop says when the agent called `goal_done` on a tree the gate has not passed.
/// the claim is not rejected, it is not yet earned: the summary stands and the work continues.
fn gate_text(gate: &Gate, goal: &str, iteration: u32, max: u32) -> String {
    format!(
        "Nudge {iteration} of {max}. You called goal_done, but `{command}` has not passed \
         since this goal was set. Run it, fix everything it reports, and run it again until it \
         ends with `{ok}`. The goal is: {goal}\n",
        command = gate.command,
        ok = gate.ok_line,
    )
}

/// the last component of a working directory: what a session is called when nothing has
/// named it, and what its tab shows.
fn default_title(cwd: &std::path::Path) -> String {
    cwd.file_name().map_or_else(
        || "session".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    )
}
