//! the harness the daemon's behaviour tests share: one daemon over a temporary directory,
//! the wire helpers a behaviour test speaks through, and nothing that belongs to one test.
#![expect(
    clippy::indexing_slicing,
    dead_code,
    reason = "shared test helper is used by only some integration tests"
)]
#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "tests assert by panicking"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use sa_core::llm::Provider;
use sa_core::test_model::{ScriptEvent, ScriptedProvider};
use sa_proto::rpc::PROTOCOL_VERSION;
use sa_proto::MAX_LINE_LEN;
use serde_json::{json, Value};
use stuffies_agent_daemon::{run, Config};
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

/// the framed connection a test speaks json-rpc over.
pub type Wire = Framed<UnixStream, LinesCodec>;

/// a daemon running over a temporary directory of its own, stopped when the test is done.
pub struct Daemon {
    dir: tempfile::TempDir,
    /// the socket it bound, so a test can ask about its mode and its liveness.
    pub socket: PathBuf,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Daemon {
    /// a daemon that replays no script and advertises no model.
    pub async fn start() -> Self {
        Self::with_provider(Arc::new(ScriptedProvider::new(Vec::new())), |_| {}).await
    }

    /// a daemon whose provider is the test's own, after `tweak` has had a look at the
    /// configuration it starts with.
    pub async fn with_provider(
        provider: Arc<dyn Provider>,
        tweak: impl FnOnce(&mut Config),
    ) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::at(dir.path());
        tweak(&mut cfg);
        Self::spawn(dir, cfg, provider).ready().await
    }

    /// a daemon replaying `script`, advertising `models`, its default model `pinned`.
    pub async fn scripted(
        script: Vec<Vec<ScriptEvent>>,
        models: Vec<String>,
        pinned: &str,
    ) -> Self {
        let provider = Arc::new(ScriptedProvider::new(script).with_models(models));
        let pinned = pinned.to_owned();
        Self::with_provider(provider, |cfg| cfg.model = pinned).await
    }

    /// stops this daemon and starts another over the same directory, as a restart does:
    /// nothing the first one held in memory survives.
    pub async fn restart(self, provider: Arc<dyn Provider>) -> Self {
        let Self {
            dir, stop, handle, ..
        } = self;
        if let Some(stop) = stop {
            stop.send(()).unwrap_or(());
        }
        drop(handle.await);
        let cfg = Config::at(dir.path());
        Self::spawn(dir, cfg, provider).ready().await
    }

    /// stops the daemon and waits for it to be gone.
    pub async fn stop(self) {
        let Self { stop, handle, .. } = self;
        if let Some(stop) = stop {
            stop.send(()).unwrap_or(());
        }
        drop(handle.await);
    }

    /// the directory the daemon works over.
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// the configuration the daemon was started with, for the test that starts a second one
    /// over the same directory.
    pub fn config(&self) -> Config {
        Config::at(self.dir.path())
    }

    /// a connection before the handshake, for the tests that send the handshake themselves.
    pub async fn connect(&self) -> Wire {
        let stream = UnixStream::connect(&self.socket).await.expect("connect");
        Framed::new(stream, LinesCodec::new_with_max_length(MAX_LINE_LEN))
    }

    /// a connection that has completed its handshake.
    pub async fn client(&self) -> Wire {
        let mut wire = self.connect().await;
        call(&mut wire, 0, "hello", hello(PROTOCOL_VERSION)).await;
        wire
    }

    fn spawn(dir: tempfile::TempDir, cfg: Config, provider: Arc<dyn Provider>) -> Self {
        let socket = cfg.socket_path.clone();
        let (stop, wait) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            run(cfg, Some(provider), async move {
                drop(wait.await);
            })
            .await
            .expect("daemon run");
        });
        Self {
            dir,
            socket,
            stop: Some(stop),
            handle,
        }
    }

    async fn ready(self) -> Self {
        for _ in 0..500 {
            if self.socket.exists() {
                return self;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("daemon socket never appeared at {}", self.socket.display());
    }
}

/// the params of a `hello` frame.
pub fn hello(protocol: u32) -> Value {
    json!({"protocol": protocol, "client": "test", "client_version": "0"})
}

/// sends one request and waits for the reply that carries its id: a notification the daemon
/// pushes while the call is in flight is read past rather than mistaken for the answer.
pub async fn call(wire: &mut Wire, id: i64, method: &str, params: Value) -> Value {
    let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    wire.send(line.to_string()).await.expect("send");
    loop {
        let raw = wire.next().await.expect("a frame").expect("a valid frame");
        let frame: Value = serde_json::from_str(&raw).expect("json");
        if frame.get("id").and_then(Value::as_i64) == Some(id) {
            return frame;
        }
    }
}

/// makes a session in `cwd` and hands back its id.
pub async fn create(wire: &mut Wire, cwd: &str) -> String {
    let response = call(wire, 1, "session.create", json!({"cwd": cwd, "title": "t"})).await;
    response["result"]["session_id"]
        .as_str()
        .expect("session id")
        .to_owned()
}

/// polls the session's log until `kind` is in it, and hands back that event.
pub async fn wait_for_kind(wire: &mut Wire, session: &str, kind: &str) -> Value {
    for _ in 0..300 {
        let replay = call(
            wire,
            9,
            "events.replay",
            json!({"session_id": session, "from_seq": 0, "limit": 5000}),
        )
        .await;
        if let Some(events) = replay["result"]["events"].as_array() {
            if let Some(event) = events.iter().find(|e| e["kind"] == kind) {
                return event.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("event {kind} never appeared");
}
