//! end-to-end tests for the v1.0 cli client.
#![allow(clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read as _, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SA: &str = env!("CARGO_BIN_EXE_sa");

/// the daemon is its own binary now, and cargo names it beside the client.
fn daemon_bin() -> PathBuf {
    std::path::Path::new(SA).with_file_name(format!("sa-daemon{}", std::env::consts::EXE_SUFFIX))
}

struct Daemon {
    child: Child,
    socket: PathBuf,
    _dir: tempfile::TempDir,
}

impl Daemon {
    // the child is waited on in `Drop`, which clippy's zombie_processes lint cannot see.
    #[allow(clippy::zombie_processes)]
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");

        // a placeholder token, so the backend starts: it refuses to run without one, and the
        // suite stays hermetic whatever the shell that started it exported. no turn here
        // reaches an endpoint, so the value never matters.
        let token = dir.path().join("token");
        std::fs::write(&token, "test-token").expect("write token");
        let child = Command::new(daemon_bin())
            .env("SA_SOCKET", &socket)
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path().join("config"))
            .env("SA_STATE_DIR", dir.path().join("state"))
            .env("SA_TOKEN_FILE", &token)
            // a closed port, so a turn fails on the connection rather than the internet.
            .env("OPENAI_API_ENDPOINT", "http://127.0.0.1:1/v1")
            .env_remove("OPENAI_API_TOKEN")
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn daemon");

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if socket.exists() {
                return Self {
                    child,
                    socket,
                    _dir: dir,
                };
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon socket never appeared at {}", socket.display());
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn hello_line() -> String {
    r#"{"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":1,"client":"test","client_version":"0"}}"#
        .to_owned()
}

/// `sa --version` names the package version and the commit the binary was built from.
#[test]
fn version_names_the_build_commit() {
    let out = Command::new(SA)
        .arg("--version")
        .output()
        .expect("run sa --version");

    assert!(
        out.status.success(),
        "sa --version failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "the package version is missing: {stdout}"
    );
    assert!(
        stdout.contains(sa_proto::BUILD_REV),
        "the build commit is missing: {stdout}"
    );
}

#[test]
fn ping_cli_reports_version() {
    let daemon = Daemon::start();

    let out = Command::new(SA)
        .arg("ping")
        .env("SA_SOCKET", &daemon.socket)
        .output()
        .expect("run sa ping");

    assert!(
        out.status.success(),
        "sa ping failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("json on stdout");
    assert!(value["version"].is_string(), "{stdout}");
    assert_eq!(value["sessions"], 0);
}

#[test]
fn ping_cli_fails_when_the_daemon_is_absent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("nope.sock");

    let out = Command::new(SA)
        .arg("ping")
        .env("SA_SOCKET", &missing)
        .output()
        .expect("run sa ping");

    assert!(!out.status.success(), "must fail without a daemon");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cannot reach daemon"), "{stderr}");
}

/// standalone builds the backend into this process, so it works with no daemon at all and
/// never contacts the socket it is pointed at.
#[test]
fn standalone_ping_needs_no_daemon() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("nope.sock");
    let token = dir.path().join("token");
    std::fs::write(&token, "test-token").expect("write token");

    let out = Command::new(SA)
        .args(["--standalone", "ping"])
        .env("SA_SOCKET", &missing)
        .env("SA_STATE_DIR", dir.path().join("state"))
        .env("SA_TOKEN_FILE", &token)
        .env("OPENAI_API_ENDPOINT", "http://127.0.0.1:1/v1")
        .env_remove("OPENAI_API_TOKEN")
        .output()
        .expect("run sa --standalone ping");

    assert!(
        out.status.success(),
        "standalone must not need a daemon: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("json on stdout");
    assert_eq!(value["sessions"], 0, "an in-memory store starts empty");
    assert!(
        !missing.exists(),
        "standalone must not create the socket it was pointed at"
    );
    assert!(
        !dir.path().join("state").join("sa.db").exists(),
        "standalone must not create a database"
    );
}

/// a standalone run leaves no session behind, so running it twice cannot see the first run.
#[test]
fn standalone_does_not_accumulate_sessions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("nope.sock");
    let token = dir.path().join("token");
    std::fs::write(&token, "test-token").expect("write token");

    for _ in 0..2 {
        let out = Command::new(SA)
            .args(["--standalone", "sessions"])
            .env("SA_SOCKET", &missing)
            .env("SA_STATE_DIR", dir.path().join("state"))
            .env("SA_TOKEN_FILE", &token)
            .env("OPENAI_API_ENDPOINT", "http://127.0.0.1:1/v1")
            .env_remove("OPENAI_API_TOKEN")
            .output()
            .expect("run sa --standalone sessions");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(!dir.path().join("state").join("sa.db").exists());
}

#[test]
fn stdio_proxy_serves_ping() {
    let daemon = Daemon::start();

    let mut child = Command::new(SA)
        .args(["rpc", "--stdio"])
        .env("SA_SOCKET", &daemon.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn proxy");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    writeln!(stdin, "{}", hello_line()).expect("write hello");
    let mut line = String::new();
    stdout.read_line(&mut line).expect("read hello response");
    let handshake: serde_json::Value = serde_json::from_str(&line).expect("json");
    assert!(handshake["error"].is_null(), "{line}");
    assert_eq!(handshake["result"]["protocol"], 1);

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"ping","params":{{}}}}"#
    )
    .expect("write ping");
    line.clear();
    stdout.read_line(&mut line).expect("read ping response");
    let ping: serde_json::Value = serde_json::from_str(&line).expect("json");
    assert!(ping["error"].is_null(), "{line}");
    assert_eq!(ping["result"]["sessions"], 0);

    drop(stdin);
    let _ = child.wait();
}

#[test]
fn stdio_proxy_relays_errors_verbatim() {
    let daemon = Daemon::start();

    let mut child = Command::new(SA)
        .args(["rpc", "--stdio"])
        .env("SA_SOCKET", &daemon.socket)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn proxy");

    let mut stdin = child.stdin.take().expect("stdin");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));

    // ping before hello must be refused, through the proxy, unchanged.
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{}}}}"#
    )
    .expect("write ping");
    let mut line = String::new();
    stdout.read_line(&mut line).expect("read response");
    let value: serde_json::Value = serde_json::from_str(&line).expect("json");
    assert_eq!(value["error"]["code"], -32003, "{line}");

    drop(stdin);
    let _ = child.wait();
}

#[test]
fn stdio_proxy_exits_nonzero_when_daemon_absent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("nope.sock");

    let status = Command::new(SA)
        .args(["rpc", "--stdio"])
        .env("SA_SOCKET", &missing)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run proxy");

    assert!(!status.success(), "proxy must fail without a daemon");
}

#[test]
fn no_subcommand_attaches_to_the_most_recent_session() {
    let daemon = Daemon::start();

    // stdin is not a terminal here, so attach falls back to line mode; with no input it
    // attaches, prints the banner, then exits on EOF.
    let out = Command::new(SA)
        .env("SA_SOCKET", &daemon.socket)
        .stdin(Stdio::null())
        .output()
        .expect("run sa with no arguments");

    assert!(
        out.status.success(),
        "sa with no arguments must attach: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("attached to"),
        "expected the attach banner, got: {stdout}"
    );
}

/// the id the attach banner names, so a test can compare two sessions.
fn attached_id(stdout: &str) -> String {
    stdout
        .split("attached to ")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or_default()
        .to_owned()
}

/// runs `sa` in the daemon's world with a closed stdin, and returns its stdout.
fn sa(daemon: &Daemon, work: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new(SA)
        .args(args)
        .env("SA_SOCKET", &daemon.socket)
        .current_dir(work)
        .stdin(Stdio::null())
        .output()
        .expect("run sa");
    assert!(
        out.status.success(),
        "sa {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// every subcommand the requirement names is one the binary offers.
#[test]
fn every_subcommand_is_a_client_except_daemon() {
    let out = Command::new(SA)
        .arg("--help")
        .output()
        .expect("run sa --help");
    assert!(out.status.success(), "sa --help failed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    for command in [
        "attach", "context", "lsp", "mcp", "ping", "rpc", "run", "sessions",
    ] {
        assert!(
            stdout.contains(command),
            "{command} is missing from --help: {stdout}"
        );
    }
}

/// the context report needs no daemon: it reads the directory itself.
#[test]
fn context_is_inspectable_before_a_session_exists() {
    let work = tempfile::tempdir().expect("workdir");
    std::fs::write(work.path().join("AGENTS.md"), "be brief").expect("write");
    let out = Command::new(SA)
        .args(["context", "--dir", work.path().to_str().expect("utf8")])
        .current_dir(work.path())
        .env("XDG_CONFIG_HOME", work.path().join("config"))
        .output()
        .expect("run sa context");
    assert!(
        out.status.success(),
        "sa context failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("AGENTS.md"), "{stdout}");
}

/// the listing names each session's id, state and title, with the age as its own column.
#[test]
fn sessions_are_listed_with_their_state() {
    let daemon = Daemon::start();
    let work = tempfile::tempdir().expect("workdir");
    let id = attached_id(&sa(&daemon, work.path(), &[]));
    assert!(!id.is_empty(), "the attach banner named no session");

    let stdout = sa(&daemon, work.path(), &["sessions"]);
    assert!(stdout.contains(&id), "{stdout}");
    assert!(stdout.contains("active"), "{stdout}");
    assert!(stdout.contains("STATE"), "{stdout}");
    let title = work
        .path()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    assert!(
        stdout.contains(&title),
        "the title is the directory: {stdout}"
    );
}

/// a directory's session is reused; `--new` is the only way to get a second one.
#[test]
fn a_new_session_is_explicit() {
    let daemon = Daemon::start();
    let work = tempfile::tempdir().expect("workdir");
    let first = attached_id(&sa(&daemon, work.path(), &[]));
    let fresh = attached_id(&sa(&daemon, work.path(), &["attach", "--new"]));
    assert!(!fresh.is_empty(), "--new named no session");
    assert_ne!(fresh, first, "--new reused the session it was told to skip");
}

/// a session id the daemon does not know is refused, and named.
#[test]
fn an_unknown_session_id_is_refused() {
    let daemon = Daemon::start();
    let out = Command::new(SA)
        .args(["attach", "--session", "nope"])
        .env("SA_SOCKET", &daemon.socket)
        .stdin(Stdio::null())
        .output()
        .expect("run sa attach");
    assert!(!out.status.success(), "an unknown session must not attach");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("nope"), "the id is not named: {stderr}");
}

/// the language server table is listed with each server's state and where it was searched for.
#[test]
fn a_missing_server_says_why() {
    let daemon = Daemon::start();
    let work = tempfile::tempdir().expect("workdir");
    let stdout = sa(&daemon, work.path(), &["lsp"]);
    assert!(stdout.contains("rust-analyzer"), "{stdout}");
    assert!(
        stdout.contains("missing") || stdout.contains("installed"),
        "no server was given a state: {stdout}"
    );
    assert!(stdout.contains("searched:"), "{stdout}");
}

/// with no mcp config, the listing says so rather than failing.
#[test]
fn an_absent_mcp_config_lists_no_servers() {
    let daemon = Daemon::start();
    let work = tempfile::tempdir().expect("workdir");
    let stdout = sa(&daemon, work.path(), &["mcp"]);
    assert!(stdout.contains("no mcp servers configured"), "{stdout}");
}

/// there is no `sa init`: the daemon makes its own runtime and state directories.
#[test]
fn first_run_needs_no_setup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = dir.path().join("run/nested");
    let state = dir.path().join("state/nested");
    let token = dir.path().join("token");
    std::fs::write(&token, "test-token").expect("write token");
    let socket = runtime.join("stuffies-agent").join("daemon.sock");

    let mut child = Command::new(daemon_bin())
        .env("XDG_RUNTIME_DIR", &runtime)
        .env_remove("SA_SOCKET")
        .env("SA_STATE_DIR", &state)
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("SA_TOKEN_FILE", &token)
        .env("OPENAI_API_ENDPOINT", "http://127.0.0.1:1/v1")
        .env_remove("OPENAI_API_TOKEN")
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !socket.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        socket.exists(),
        "the daemon did not create its runtime directory at {}",
        socket.display()
    );
    assert!(
        state.join("sa.db").exists(),
        "the daemon did not create its state directory at {}",
        state.display()
    );
    let _ = child.kill();
    let _ = child.wait();
}

/// a missing token is an error at start: the daemon refuses to run rather than serving
/// turns it cannot answer. the environment is the child process's own, so nothing here
/// touches the environment the test runs in.
///
/// Requirement: Credentials belong to the daemon
/// The daemon SHALL read the endpoint from `OPENAI_API_ENDPOINT` and the token from
/// `OPENAI_API_TOKEN`, or from the file named by `SA_TOKEN_FILE`. That file MAY hold the token
/// alone or an environment file with an `OPENAI_API_TOKEN` or `VLLM_API_KEY` line, quoted or bare.
/// Clients SHALL never see a key.
#[test]
fn a_missing_token_is_an_error_at_start() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut child = Command::new(daemon_bin())
        .env("SA_SOCKET", dir.path().join("daemon.sock"))
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .env("SA_STATE_DIR", dir.path().join("state"))
        .env("SA_TOKEN_FILE", dir.path().join("absent"))
        .env_remove("OPENAI_API_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon");

    // a daemon that started anyway would run for ever, so the wait is bounded and the child
    // is killed rather than left behind.
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break Some(status);
        }
        if Instant::now() >= deadline {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let Some(status) = status else {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the daemon started without a token and kept running");
    };
    assert!(!status.success(), "a missing token must fail the start");
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert!(
        stderr.contains("no model credentials"),
        "the cause is not named: {stderr}"
    );
}

/// a turn that never reached its own end is a failure, and the exit status is the only way
/// a script watching `sa run` learns that.
#[test]
fn run_cli_exits_nonzero_when_the_turn_fails() {
    let daemon = Daemon::start();
    let work = tempfile::tempdir().expect("workdir");

    let out = Command::new(SA)
        .args(["run", "-p", "hello"])
        .env("SA_SOCKET", &daemon.socket)
        .current_dir(work.path())
        .stdin(Stdio::null())
        .output()
        .expect("run sa run");

    assert!(
        !out.status.success(),
        "a failed turn must exit non-zero: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("turn interrupted"), "{stderr}");
    // the cause is named, so a script can tell a failed turn from a failed client.
    assert!(stderr.contains("llm"), "the cause is named: {stderr}");
}

#[test]
fn opening_sa_where_a_session_runs_returns_to_that_session() {
    let daemon = Daemon::start();
    let work = tempfile::tempdir().expect("workdir");

    let run = |dir: &std::path::Path| {
        let out = Command::new(SA)
            .env("SA_SOCKET", &daemon.socket)
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .expect("run sa");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let first = run(work.path());
    let id = first
        .split("attached to ")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or_default()
        .to_owned();
    assert!(!id.is_empty(), "expected a session id, got: {first}");

    let second = run(work.path());
    assert!(
        second.contains(&id),
        "the directory already had session {id}, got: {second}"
    );

    // and a different directory gets its own session rather than that one.
    let elsewhere = tempfile::tempdir().expect("other dir");
    let third = run(elsewhere.path());
    assert!(
        !third.contains(&id),
        "a new directory must not reuse {id}: {third}"
    );
}
