//! behaviour tests for the v1.0 daemon skeleton.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]

use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use futures_util::{SinkExt as _, StreamExt as _};
use sa_core::test_model::ScriptedProvider;
use sa_proto::rpc::PROTOCOL_VERSION;
use sa_proto::MAX_LINE_LEN;
use serde_json::{json, Value};
use stuffies_agent_daemon::{run, Config};

mod common;

use common::{call, hello, Daemon};

#[tokio::test]
async fn socket_is_0600_and_dir_is_0700() {
    let daemon = Daemon::start().await;

    let socket_mode = std::fs::metadata(&daemon.socket)
        .expect("socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(socket_mode, 0o600, "socket mode");

    let runtime_dir = daemon.root().join("run");
    let dir_mode = std::fs::metadata(&runtime_dir)
        .expect("dir metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "runtime dir mode");

    daemon.stop().await;
}

#[tokio::test]
async fn serves_ping_over_socket() {
    let daemon = Daemon::start().await;
    let mut framed = daemon.connect().await;

    let handshake = call(&mut framed, 1, "hello", hello(PROTOCOL_VERSION)).await;
    assert_eq!(handshake["result"]["protocol"], PROTOCOL_VERSION);

    let ping = call(&mut framed, 2, "ping", json!({})).await;
    assert!(ping["error"].is_null(), "ping failed: {ping}");
    assert_eq!(ping["result"]["sessions"], 0);
    assert!(ping["result"]["version"].is_string());

    daemon.stop().await;
}

#[tokio::test]
async fn rejects_ping_before_hello() {
    let daemon = Daemon::start().await;
    let mut framed = daemon.connect().await;

    let response = call(&mut framed, 1, "ping", json!({})).await;
    assert_eq!(response["error"]["code"], -32003, "handshake_required");

    daemon.stop().await;
}

#[tokio::test]
async fn rejects_version_mismatch_naming_both() {
    let daemon = Daemon::start().await;
    let mut framed = daemon.connect().await;

    let response = call(&mut framed, 1, "hello", hello(PROTOCOL_VERSION + 1)).await;
    assert_eq!(response["error"]["code"], -32000, "version_mismatch");

    let text = response["error"]["message"].as_str().expect("message");
    assert!(text.contains(&PROTOCOL_VERSION.to_string()), "{text}");
    assert!(text.contains(&(PROTOCOL_VERSION + 1).to_string()), "{text}");

    daemon.stop().await;
}

#[tokio::test]
async fn rejects_oversized_line_and_closes() {
    let daemon = Daemon::start().await;
    let mut framed = daemon.connect().await;

    call(&mut framed, 1, "hello", hello(PROTOCOL_VERSION)).await;

    let oversized = "a".repeat(MAX_LINE_LEN + 1);
    framed.send(oversized).await.expect("send oversized line");

    let raw = framed
        .next()
        .await
        .expect("an error frame")
        .expect("a valid frame");
    let response: Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(response["error"]["code"], -32002, "line_too_long");

    // the connection is closed afterwards, not left desynchronised.
    assert!(framed.next().await.is_none(), "connection must close");

    daemon.stop().await;
}

#[tokio::test]
async fn malformed_json_is_a_parse_error() {
    let daemon = Daemon::start().await;
    let mut framed = daemon.connect().await;

    framed.send("{not json".to_owned()).await.expect("send");
    let raw = framed.next().await.expect("a frame").expect("valid frame");
    let response: Value = serde_json::from_str(&raw).expect("json");
    assert_eq!(response["error"]["code"], -32700, "parse_error");

    daemon.stop().await;
}

#[tokio::test]
async fn a_json_frame_that_is_not_a_request_is_an_invalid_request() {
    let daemon = Daemon::start().await;

    for line in [
        // the wrong dialect.
        r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#,
        // no jsonrpc member at all.
        r#"{"id":1,"method":"ping"}"#,
        // no method to call.
        r#"{"jsonrpc":"2.0","id":1}"#,
    ] {
        // one connection per case: the daemon answers and closes on a bad frame.
        let mut framed = daemon.connect().await;
        framed.send(line.to_owned()).await.expect("send");
        let raw = framed.next().await.expect("a frame").expect("valid frame");
        let response: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(
            response["error"]["code"], -32600,
            "{line} is valid json, so it is an invalid request: {response}"
        );
    }

    daemon.stop().await;
}

#[tokio::test]
async fn shutdown_removes_the_socket() {
    let daemon = Daemon::start().await;
    let socket = daemon.socket.clone();
    assert!(socket.exists());

    daemon.stop().await;
    assert!(!socket.exists(), "socket must be removed on shutdown");
}

#[tokio::test]
async fn refuses_to_bind_over_a_live_daemon() {
    let daemon = Daemon::start().await;

    let cfg = daemon.config();
    let err = run(
        cfg,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        async {},
    )
    .await
    .expect_err("must refuse");
    assert!(
        err.to_string().contains("another daemon"),
        "unexpected error: {err}"
    );

    daemon.stop().await;
}

#[tokio::test]
async fn bind_creates_a_missing_socket_directory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("deep").join("nested").join("daemon.sock");
    assert!(!socket.parent().expect("parent").exists());

    let listener = stuffies_agent_daemon::socket::bind(&socket).expect("bind");
    drop(listener);

    assert!(socket.exists(), "socket must be created");
    let mode = std::fs::metadata(socket.parent().expect("parent"))
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700, "created directory must be 0700");
}

#[test]
fn the_default_state_dir_is_absolute_and_outside_the_cwd() {
    // an unset XDG_STATE_HOME must fall back to $HOME/.local/state, never to `./.sa`.
    let cfg = Config::from_app(sa_paths::AppConfig::default(), sa_paths::config_path());
    assert!(
        cfg.state_dir.is_absolute(),
        "state dir must be absolute, got {}",
        cfg.state_dir.display()
    );
    assert!(
        !cfg.state_dir.starts_with("."),
        "state dir must not be relative: {}",
        cfg.state_dir.display()
    );
}
