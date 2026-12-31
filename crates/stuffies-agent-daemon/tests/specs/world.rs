//! the shared world every scenario acts in.
//!
//! one struct, because a scenario is a claim about the daemon and the daemon is one thing:
//! a workspace, a store, a manager with a scripted provider, and whatever the last call
//! answered. helpers here are the vocabulary the steps share, so a step reads as the
//! behaviour it checks rather than as setup.

use std::path::PathBuf;
use std::sync::Arc;

use sa_core::agent::ToolExecutor as _;
use sa_core::llm::{ModelInfo, Provider};
use sa_core::manager::{Manager, ManagerConfig, NewTurn};
use sa_core::store::Store;
use sa_core::test_model::{done, text, ScriptEvent, ScriptedProvider};
use sa_core::tools::ToolRegistry;
use sa_proto::session::{Event, SessionState};
use serde_json::{json, Value};

/// one scenario's world.
#[derive(Default)]
pub struct Spec {
    /// the directory the scenario works in, which is also the workspace a tool sees.
    pub dir: Option<tempfile::TempDir>,
    /// a directory outside the workspace, for the scenarios that reach past it.
    pub outside: Option<tempfile::TempDir>,
    /// where the daemon keeps what is its own: the database and the checkpoints. never the
    /// workspace, which is the whole point of the scenario that checks it.
    pub state: Option<tempfile::TempDir>,
    /// where checkpoints are written, which is outside the workspace the same way.
    pub store: Option<tempfile::TempDir>,
    /// the script the provider replays, consumed one stream at a time.
    pub script: Vec<Vec<ScriptEvent>>,
    pub models: Vec<ModelInfo>,
    /// the deadline for one turn, in seconds.
    pub turn_timeout_secs: u64,
    /// the deadline for one tool call, in seconds.
    pub tool_timeout_secs: u64,
    /// a provider that accepts a request and never answers, for the timeout scenario.
    pub hang: bool,
    /// the mcp hub the manager's tool registry carries, for a scenario with a broken server.
    pub mcp: Option<Arc<sa_core::mcp::Hub>>,
    pub manager: Option<Arc<Manager>>,
    /// the provider the manager replays, kept so a later step can feed it another stream.
    pub provider: Option<Arc<ScriptedProvider>>,
    pub session: Option<String>,
    /// what a tool call answered, or the reason it did not.
    pub outcome: Option<Result<String, String>>,
    /// the last error any step produced, for the steps that expect one.
    pub error: Option<String>,
    /// a line of a listing or a rendered answer, when the step produced one.
    pub rendered: Option<String>,
    /// the wire: a dispatcher over the same manager, and one connection to drive it.
    pub wire: Option<(
        sa_core::dispatcher::Dispatcher,
        sa_core::dispatcher::ConnState,
    )>,
    /// the last response frame the wire produced.
    pub response: Option<Value>,
    /// a real client over a socketpair, served by this scenario's daemon.
    pub client: Option<sa_client::Client>,
    /// the plain tool registry, kept across calls so a read then write shares what was seen.
    tools: Option<sa_core::tools::ToolRegistry>,
}

impl std::fmt::Debug for Spec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Spec")
            .field("session", &self.session)
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

impl Spec {
    pub fn root(&self) -> PathBuf {
        self.dir
            .as_ref()
            .expect("a workspace step comes first")
            .path()
            .to_path_buf()
    }

    /// the workspace, made on first use so a scenario that opens with a call needs no given.
    pub fn ensure_dir(&mut self) -> PathBuf {
        if self.dir.is_none() {
            self.dir = Some(tempfile::tempdir().expect("tempdir"));
        }
        self.root()
    }

    /// a file in the workspace, with its parents.
    pub fn write_file(&mut self, path: &str, body: &str) {
        let target = self.ensure_dir().join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&target, body).expect("write");
    }

    pub fn read_file(&self, path: &str) -> String {
        std::fs::read_to_string(self.root().join(path)).expect("read")
    }

    pub fn exists(&self, path: &str) -> bool {
        self.root().join(path).exists()
    }

    /// a directory outside the workspace, made on first use.
    pub fn outside_dir(&mut self) -> PathBuf {
        if self.outside.is_none() {
            self.outside = Some(tempfile::tempdir().expect("outside"));
        }
        self.outside.as_ref().expect("outside").path().to_path_buf()
    }

    /// a directory outside the workspace holding one file, and a link to it from inside.
    pub fn link_out(&mut self, name: &str) {
        let root = self.ensure_dir();
        let outside = self.outside_dir();
        std::fs::write(outside.join("secret"), "beyond\n").expect("write");
        std::os::unix::fs::symlink(&outside, root.join(name)).expect("symlink");
    }

    /// a registry over the workspace. rebuilt each time, because it holds only the path.
    /// hands the provider the streams this step set up, so a later turn has one to replay.
    pub fn feed_script(&mut self) {
        if let Some(provider) = &self.provider {
            for stream in std::mem::take(&mut self.script) {
                provider.push(stream);
            }
        }
    }

    /// the checkpoint root: a directory of its own, never inside the workspace.
    pub fn store_root(&mut self) -> PathBuf {
        if self.store.is_none() {
            self.store = Some(tempfile::tempdir().expect("store"));
        }
        self.store.as_ref().expect("store").path().to_path_buf()
    }

    /// the projects root the scenario's workspace lives under.
    pub fn projects_root(&self) -> PathBuf {
        self.root()
            .parent()
            .and_then(std::path::Path::parent)
            .map_or_else(|| self.root(), std::path::Path::to_path_buf)
    }

    /// the context root for this scenario.
    pub fn context_root(&self) -> PathBuf {
        self.root().join("context")
    }

    /// the context directory for the scenario's own project.
    pub fn project_context_dir(&self) -> PathBuf {
        let root = self.root();
        let projects = self.projects_root();
        let project = sa_core::project::containing(&projects, &root).expect("project");
        self.context_root().join(project.group).join(project.name)
    }

    /// writes a context file for the scenario's project.
    pub fn write_context(&mut self, path: &str, body: &str) {
        self.ensure_dir();
        let target = self.project_context_dir().join(path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&target, body).expect("write");
    }

    pub fn state_dir(&self) -> PathBuf {
        self.state
            .as_ref()
            .expect("a manager step comes first")
            .path()
            .to_path_buf()
    }

    pub fn registry(&self) -> ToolRegistry {
        ToolRegistry::new(self.root())
    }

    /// calls a built-in tool and keeps what it answered.
    pub async fn call_tool(&mut self, name: &str, args: Value) {
        let root = self.ensure_dir();
        let registry = self.tools.get_or_insert_with(|| ToolRegistry::new(root));
        let call = sa_core::llm::ToolCall::new("spec", name, args.to_string());
        self.outcome = Some(registry.execute(call).await.map(|outcome| outcome.output));
    }

    /// calls a tool that needs the daemon's hubs, which the plain registry does not carry.
    pub async fn call_with_hubs(&mut self, name: &str, args: Value) {
        self.ensure_dir();
        let registry = ToolRegistry::with_hubs(
            self.root(),
            std::sync::Arc::new(sa_core::mcp::Hub::empty()),
            std::sync::Arc::new(sa_core::lsp::Hub::new()),
        );
        let call = sa_core::llm::ToolCall::new("spec", name, args.to_string());
        self.outcome = Some(registry.execute(call).await.map(|outcome| outcome.output));
    }

    /// calls the `lsp` tool, which needs the hub the plain registry does not carry.
    pub async fn call_lsp(&mut self, args: Value) {
        self.call_with_hubs("lsp", args).await;
    }

    /// calls the web fetch tool's own rule, with the local-network permission passed in the
    /// way the tool passes the environment's, so a page on loopback needs no environment set.
    pub async fn call_web_fetch(&mut self, url: &str, local: sa_core::web::LocalNetwork) {
        self.ensure_dir();
        self.outcome = Some(
            sa_core::web::fetch_with(url, local)
                .await
                .map_err(|err| err.to_string()),
        );
    }

    /// searches the endpoint named, which is what the web search tool defaults to.
    pub async fn call_web_search(&mut self, endpoint: &str, query: &str) {
        self.ensure_dir();
        self.outcome = Some(
            sa_core::web::search_with(endpoint, query, 5)
                .await
                .map_err(|err| err.to_string()),
        );
    }

    /// the answer to the last tool call, or a panic naming what went wrong instead.
    pub fn answered(&self) -> &str {
        match self.outcome.as_ref().expect("a call step comes first") {
            Ok(text) => text,
            Err(error) => panic!("the call failed: {error}"),
        }
    }

    /// the refusal to the last tool call.
    pub fn refused(&self) -> &str {
        match self.outcome.as_ref().expect("a call step comes first") {
            Ok(text) => panic!("the call was accepted: {text}"),
            Err(error) => error,
        }
    }

    // ---- the daemon -------------------------------------------------

    /// a manager over a store in the workspace, replaying the script the scenario set.
    pub fn ensure_manager(&mut self) -> Arc<Manager> {
        if let Some(manager) = &self.manager {
            return Arc::clone(manager);
        }
        self.ensure_dir();
        let state = tempfile::tempdir().expect("state");
        let dir = state.path().to_path_buf();
        self.state = Some(state);
        self.manager_at(&dir)
    }

    /// a manager over the store at `dir`.
    fn manager_at(&mut self, dir: &std::path::Path) -> Arc<Manager> {
        let workspace = self.ensure_dir();
        let projects_dir = workspace
            .parent()
            .and_then(std::path::Path::parent)
            .map_or_else(|| workspace.clone(), std::path::Path::to_path_buf);
        let context_dir = workspace.join("context");
        let store = Store::open(&dir.join("sa.db")).expect("store");
        let scripted = Arc::new(ScriptedProvider::new(std::mem::take(&mut self.script)));
        let provider: Arc<dyn Provider> = if self.hang {
            Arc::new(HangingProvider)
        } else {
            scripted.clone()
        };
        let manager = Arc::new(Manager::new(
            store,
            Arc::new(
                ManagerConfig::new("test-host".to_owned(), provider)
                    .with_max_tokens(None)
                    .with_lock_dir(dir.join("locks"))
                    .with_checkpoint_dir(dir.join("checkpoints"))
                    .with_spill_dir(dir.join("spill"))
                    .with_projects_dir(projects_dir)
                    .with_context_dir(context_dir)
                    .with_turn_timeout_secs(if self.turn_timeout_secs == 0 {
                        30
                    } else {
                        self.turn_timeout_secs
                    })
                    .with_tool_timeout_secs(if self.tool_timeout_secs == 0 {
                        600
                    } else {
                        self.tool_timeout_secs
                    })
                    .with_aux_budget_secs(5)
                    .with_models(Arc::new(std::sync::Mutex::new(std::mem::take(
                        &mut self.models,
                    ))))
                    .with_mcp(
                        self.mcp
                            .clone()
                            .unwrap_or_else(|| Arc::new(sa_core::mcp::Hub::empty())),
                    )
                    .with_lsp(Arc::new(sa_core::lsp::Hub::new()))
                    // the goal scenarios script this project's own gate, so the workspace under
                    // test is given it: nothing in the manager assumes a command any more.
                    .with_gate(Some(sa_core::manager::Gate::new(
                        "./ci/gate.sh",
                        "gate: ok",
                    ))),
            ),
        ));
        self.provider = Some(scripted);
        self.manager = Some(Arc::clone(&manager));
        manager
    }

    /// a manager over the same store, as a daemon restart makes one: nothing held in memory
    /// survives and everything the manager knows is read back from the database.
    pub fn restart_manager(&mut self) -> Arc<Manager> {
        let dir = self.state_dir();
        self.manager = None;
        self.provider = None;
        self.manager_at(&dir)
    }

    /// a real client library connection over a socketpair, served by the daemon this scenario
    /// built, so the library's own contract is exercised rather than the dispatcher's.
    pub fn ensure_client(&mut self) -> &mut sa_client::Client {
        if self.client.is_none() {
            let manager = self.ensure_manager();
            let dispatcher = Arc::new(sa_core::dispatcher::Dispatcher::new(Arc::clone(&manager)));
            let (ours, theirs) = tokio::net::UnixStream::pair().expect("socketpair");
            tokio::spawn(async move {
                drop(stuffies_agent_daemon::conn::serve(theirs, dispatcher, manager).await);
            });
            self.client = Some(sa_client::Client::from_stream(ours));
        }
        self.client.as_mut().expect("a client")
    }

    /// a session in the workspace, made on first use.
    pub fn ensure_session(&mut self) -> String {
        if let Some(id) = &self.session {
            return id.clone();
        }
        let dir = self.ensure_dir();
        let manager = self.ensure_manager();
        let id = manager
            .create_session(dir.to_str().expect("utf8"), None, "test")
            .expect("create")
            .session_id;
        self.session = Some(id.clone());
        id
    }

    const fn ensure_manager_ref(&self) -> &Arc<Manager> {
        self.manager.as_ref().expect("a manager step comes first")
    }

    /// appends an event to the session's log, the way the daemon does.
    pub fn record(&self, kind: &str, payload: Value) {
        let id = self.session.as_ref().expect("a session step comes first");
        self.ensure_manager_ref()
            .append(id, kind, &payload)
            .expect("append");
    }

    /// the session's events, oldest first.
    pub fn events(&self) -> Vec<Event> {
        let id = self.session.as_ref().expect("a session step comes first");
        self.ensure_manager_ref()
            .store()
            .events_since(id, 0, 10_000)
            .expect("events")
            .0
    }

    /// the payloads of one kind, in order.
    pub fn of_kind(&self, kind: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|event| event.kind == kind)
            .map(|event| event.payload)
            .collect()
    }

    pub fn set_state(&mut self, state: SessionState) {
        let id = self.ensure_session();
        self.ensure_manager()
            .store()
            .set_session_state(&id, state)
            .expect("state");
    }

    /// runs one turn to its end and waits for the terminal event, because the manager starts
    /// a turn in the background and a scenario has to be able to look at the log afterwards.
    pub async fn run_turn(&mut self, prompt: &str) {
        let id = self.ensure_session();
        let manager = self.ensure_manager();
        self.feed_script();
        manager
            .start_turn(&NewTurn::new(&id, prompt).detached())
            .expect("start");
        self.wait_for_idle().await;
    }

    /// how long a scenario waits for the background before calling that a hang.
    ///
    /// a poll with a deadline, not a sleep: the difference is the whole point. a fixed sleep
    /// passed on an idle machine and failed in a full parallel run, and it blocked the
    /// runtime it was waiting on.
    const SETTLE: std::time::Duration = std::time::Duration::from_secs(10);

    /// waits until the session has no turn in flight and its newest turn event is terminal.
    ///
    /// both halves are needed. a turn runs in the background, and a queued message starts the
    /// next one as the last settles, so the slot can be busy again the instant the previous
    /// turn finished: `turn_status` alone reads as settled in that gap.
    pub async fn wait_for_idle(&mut self) {
        let id = self.ensure_session();
        let manager = self.ensure_manager();
        let deadline = sa_core::clock::now()
            .checked_add(Self::SETTLE)
            .expect("deadline");
        loop {
            let running = manager.turn_status(&id).state == "running";
            if !running && turn_is_terminal(&manager, &id) {
                return;
            }
            assert!(
                sa_core::clock::now() < deadline,
                "the session never went idle"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// waits until a turn has started with a prompt containing `needle`.
    ///
    /// the observable a chained turn offers is its own prompt. the manager releases the turn's
    /// slot and takes the next one in two steps, so "nothing is running" is a moment that
    /// genuinely exists between them and says nothing about whether the chain has finished.
    pub async fn wait_for_prompt(&mut self, needle: &str) {
        let id = self.ensure_session();
        let manager = self.ensure_manager();
        let deadline = sa_core::clock::now()
            .checked_add(Self::SETTLE)
            .expect("deadline");
        loop {
            let seen = manager
                .store()
                .events_since(&id, 0, 10_000)
                .expect("events")
                .0
                .iter()
                .any(|event| {
                    event.kind == sa_proto::session::kinds::TURN_STARTED
                        && event
                            .payload
                            .get("prompt")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|prompt| prompt.contains(needle))
                });
            if seen {
                return;
            }
            assert!(
                sa_core::clock::now() < deadline,
                "no turn started with {needle:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// waits until an event of `kind` is in the log, for a step that has to act mid-turn.
    ///
    /// "the turn is running" is not observable on its own: the slot is taken before the task
    /// starts. an event the turn produced is.
    pub async fn wait_for_event(&mut self, kind: &str) {
        let id = self.ensure_session();
        let manager = self.ensure_manager();
        let deadline = sa_core::clock::now()
            .checked_add(Self::SETTLE)
            .expect("deadline");
        while manager
            .store()
            .last_event_of_kind(&id, &[kind])
            .ok()
            .flatten()
            .is_none()
        {
            assert!(
                sa_core::clock::now() < deadline,
                "no {kind} was ever recorded"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    // ---- the wire ---------------------------------------------------

    /// a handshaken dispatcher over the same manager, so a scenario can drive the protocol
    /// the way a client does.
    pub fn ensure_wire(&mut self) {
        if self.wire.is_some() {
            return;
        }
        let manager = self.ensure_manager();
        let dispatcher = sa_core::dispatcher::Dispatcher::new(manager);
        let mut conn = sa_core::dispatcher::ConnState::new(1);
        let hello = sa_proto::rpc::Request::new(
            sa_proto::rpc::Id::Number(1),
            "hello",
            Some(json!({"protocol": 1, "client": "spec", "client_version": "0"})),
        );
        let _ = dispatcher.handle(&mut conn, hello);
        self.wire = Some((dispatcher, conn));
    }

    /// sends one request over the wire and keeps the frame that came back.
    pub fn rpc(&mut self, method: &str, params: Value) {
        self.ensure_wire();
        let (dispatcher, conn) = self.wire.as_mut().expect("a wire step comes first");
        let request =
            sa_proto::rpc::Request::new(sa_proto::rpc::Id::Number(7), method, Some(params));
        let response = dispatcher.handle(conn, request);
        self.response = Some(response.map_or(Value::Null, |frame| {
            serde_json::to_value(frame).expect("frame")
        }));
    }

    /// sends a raw request frame, for the ones that are malformed on purpose.
    pub fn rpc_request(&mut self, request: sa_proto::rpc::Request) {
        self.ensure_wire();
        let (dispatcher, conn) = self.wire.as_mut().expect("a wire step comes first");
        let response = dispatcher.handle(conn, request);
        self.response = Some(response.map_or(Value::Null, |frame| {
            serde_json::to_value(frame).expect("frame")
        }));
    }

    /// the error code of the last response, when it carried one.
    pub fn code(&self) -> i64 {
        self.response
            .as_ref()
            .and_then(|frame| frame["error"]["code"].as_i64())
            .unwrap_or_else(|| panic!("no error code in {:?}", self.response))
    }

    /// the message of the last response's error.
    pub fn message(&self) -> String {
        self.response
            .as_ref()
            .and_then(|frame| frame["error"]["message"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    /// the result of the last response, or a panic naming the error it carried.
    pub fn result(&self) -> Value {
        self.response
            .as_ref()
            .and_then(|frame| frame.get("result"))
            .cloned()
            .unwrap_or_else(|| panic!("no result in {:?}", self.response))
    }
}

/// a local http server that answers every request with `body`, so a scenario about the
/// network needs no network. it runs until the process ends, which for a scenario is the
/// same thing.
pub async fn serve(body: Vec<u8>) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0_u8; 8192];
                drop(stream.read(&mut buf).await);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(head.as_bytes()).await.unwrap_or(());
                stream.write_all(&body).await.unwrap_or(());
                stream.flush().await.unwrap_or(());
            });
        }
    });
    format!("http://{addr}/")
}

/// whether the newest turn event in the session's log is a terminal one.
///
/// the log is the record of what happened; the manager's slot is the record of what is
/// running now. settling needs both, because they change at different moments.
fn turn_is_terminal(manager: &Manager, id: &str) -> bool {
    let mut kinds = vec![sa_proto::session::kinds::TURN_STARTED];
    kinds.extend_from_slice(sa_proto::session::kinds::TURN_TERMINAL);
    manager
        .store()
        .last_event_of_kind(id, &kinds)
        .ok()
        .flatten()
        // no turn at all is a session with nothing in flight, which is idle.
        .is_none_or(|event| event.kind != sa_proto::session::kinds::TURN_STARTED)
}

/// a provider that accepts a request and never answers, so the turn is stalled while the
/// clock runs. the sender is leaked, so the stream never closes on its own.
struct HangingProvider;

impl Provider for HangingProvider {
    fn model(
        &self,
        model: &str,
    ) -> Result<
        sa_core::rig_core::DynModel<sa_core::rig_core::operation::Completion>,
        sa_core::llm::LlmError,
    > {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let _leaked = Box::leak(Box::new(tx));
        Ok(sa_core::test_model::model_from_receiver(model, rx))
    }
}

/// a scripted stream that answers with one sentence and stops.
pub fn says(sentence: &str) -> Vec<ScriptEvent> {
    vec![text(sentence.to_owned()), done("stop".to_owned(), 1, 1, 0)]
}

/// a model with a window and the effort values it accepts.
pub fn model_with(id: &str, limit: Option<u64>, efforts: &[&str]) -> ModelInfo {
    ModelInfo::new(id, limit, efforts.iter().map(|e| (*e).to_owned()).collect())
}
