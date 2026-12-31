//! end-to-end tests for the v1.0 cli client.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "tests assert by panicking"
)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

const CLIENT: &str = env!("CARGO_BIN_EXE_sa");

/// a client process with a clean environment; tests that speak to a daemon point
/// `XDG_CONFIG_HOME` at the config root they wrote.
fn client() -> Command {
    let mut command = Command::new(CLIENT);
    for var in [
        "SA_REMOTE",
        "SA_DAEMON_KEY",
        "SA_SOCKET",
        "SA_DIR",
        "SA_STATE_DIR",
        "SA_TOKEN_FILE",
        "OPENAI_API_ENDPOINT",
        "OPENAI_API_TOKEN",
    ] {
        command.env_remove(var);
    }
    command
}

/// the daemon is its own binary now, and cargo names it beside the client.
fn daemon_bin() -> PathBuf {
    std::path::Path::new(CLIENT).with_file_name(format!(
        "stuffies-agent-daemon{}",
        std::env::consts::EXE_SUFFIX
    ))
}

/// writes a managed config file under `dir/config/stuffies-agent/config.json` and returns
/// the config home to hand the client or daemon in `XDG_CONFIG_HOME`.
fn write_config(dir: &Path, value: &serde_json::Value) -> PathBuf {
    let home = dir.join("config");
    let file = home.join("stuffies-agent").join("config.json");
    std::fs::create_dir_all(file.parent().expect("parent")).expect("config dirs");
    std::fs::write(&file, serde_json::to_string_pretty(value).expect("json")).expect("write");
    home
}

/// a config that points the daemon and client at explicit paths and a closed provider port.
fn test_config(socket: &Path, root: &Path) -> serde_json::Value {
    let app = root.join("app");
    let state = root.join("state");
    let token = root.join("token");
    std::fs::write(&token, "test-token").expect("write token");
    serde_json::json!({
        "paths": {
            "runtime_dir": root,
            "socket_path": socket,
            "state_dir": state,
            "data_dir": app,
        },
        "providers": {
            "active": "default",
            "profiles": [{
                "id": "default",
                "vendor": "openai",
                "format": "openai",
                "model": "",
                "base_url": "http://127.0.0.1:1/v1",
                "token_file": token,
            }]
        }
    })
}

struct Daemon {
    child: Child,
    config_home: PathBuf,
    dir: tempfile::TempDir,
}

impl Daemon {
    // the child is waited on in `Drop`, which clippy's zombie_processes lint cannot see.
    #[expect(
        clippy::zombie_processes,
        reason = "the child is waited on in Drop, which the lint cannot see"
    )]
    #[expect(
        clippy::disallowed_methods,
        reason = "a synchronous test helper polls for the daemon socket with a short sleep"
    )]
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let config_home = write_config(dir.path(), &test_config(&socket, dir.path()));
        let child = Command::new(daemon_bin())
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_STATE_HOME", dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .stderr(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn daemon");

        let deadline = sa_core::clock::now()
            .checked_add(Duration::from_secs(10))
            .expect("deadline");
        while sa_core::clock::now() < deadline {
            if socket.exists() {
                return Self {
                    child,
                    config_home,
                    dir,
                };
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("daemon socket never appeared at {}", socket.display());
    }
}

impl Daemon {
    /// the sa directory the daemon was given, where its projects live.
    fn app_dir(&self) -> PathBuf {
        self.dir.path().join("app")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        drop(self.child.kill());
        drop(self.child.wait());
    }
}

fn hello_line() -> String {
    r#"{"jsonrpc":"2.0","id":1,"method":"hello","params":{"protocol":1,"client":"test","client_version":"0"}}"#
        .to_owned()
}

/// `sa --version` names the package version and the commit the binary was built from.
#[test]
fn version_names_the_build_commit() {
    let out = client()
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

    let out = client()
        .arg("ping")
        .env("XDG_CONFIG_HOME", &daemon.config_home)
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
    let config_home = write_config(
        dir.path(),
        &serde_json::json!({"paths": {"socket_path": missing}}),
    );

    let out = client()
        .arg("ping")
        .env("XDG_CONFIG_HOME", &config_home)
        .output()
        .expect("run sa ping");

    assert!(!out.status.success(), "must fail without a daemon");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cannot reach daemon"), "{stderr}");
}

#[test]
fn stdio_proxy_serves_ping() {
    let daemon = Daemon::start();

    let mut child = client()
        .args(["rpc", "--stdio"])
        .env("XDG_CONFIG_HOME", &daemon.config_home)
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
    drop(child.wait());
}

#[test]
fn stdio_proxy_relays_errors_verbatim() {
    let daemon = Daemon::start();

    let mut child = client()
        .args(["rpc", "--stdio"])
        .env("XDG_CONFIG_HOME", &daemon.config_home)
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
    drop(child.wait());
}

#[test]
fn stdio_proxy_exits_nonzero_when_daemon_absent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("nope.sock");
    let config_home = write_config(
        dir.path(),
        &serde_json::json!({"paths": {"socket_path": missing}}),
    );

    let status = client()
        .args(["rpc", "--stdio"])
        .env("XDG_CONFIG_HOME", &config_home)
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
    let out = client()
        .env("XDG_CONFIG_HOME", &daemon.config_home)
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
    let out = client()
        .args(args)
        .env("XDG_CONFIG_HOME", &daemon.config_home)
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
    let out = client().arg("--help").output().expect("run sa --help");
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
    let app = work.path().join("app");
    let project = app.join("projects/work/demo");
    std::fs::create_dir_all(&project).expect("dirs");
    std::fs::create_dir_all(app.join("context/work/demo")).expect("dirs");
    std::fs::write(app.join("context/work/demo/AGENTS.md"), "be brief").expect("write");
    let config_home = write_config(
        work.path(),
        &serde_json::json!({"paths": {"data_dir": app}}),
    );
    let out = client()
        .args(["context", "--dir", project.to_str().expect("utf8")])
        .current_dir(work.path())
        .env("XDG_CONFIG_HOME", config_home)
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
    assert!(
        stdout.contains("default"),
        "the title names the project directory: {stdout}"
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
    let out = client()
        .args(["attach", "--session", "nope"])
        .env("XDG_CONFIG_HOME", &daemon.config_home)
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
#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous test helper polls for the daemon socket with a short sleep"
)]
fn first_run_needs_no_setup() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = dir.path().join("run/nested");
    let state = dir.path().join("state/nested");
    let socket = runtime.join("stuffies-agent").join("daemon.sock");

    let mut child = Command::new(daemon_bin())
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("XDG_STATE_HOME", &state)
        .env("XDG_DATA_HOME", dir.path().join("data"))
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .stderr(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    let deadline = sa_core::clock::now()
        .checked_add(Duration::from_secs(10))
        .expect("deadline");
    while sa_core::clock::now() < deadline && !socket.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        socket.exists(),
        "the daemon did not create its runtime directory at {}",
        socket.display()
    );
    assert!(
        state.join("stuffies-agent/sa.db").exists(),
        "the daemon did not create its state directory at {}",
        state.display()
    );
    drop(child.kill());
    drop(child.wait());
}

/// a missing token does not stop the daemon: the provider manager has to stay reachable so
/// the operator can configure one. the missing credential fails on the first model call.
///
/// Requirement: Credentials belong to the daemon
/// The daemon SHALL start without provider credentials so the provider manager can be used,
/// and SHALL fail a model call that has none with the missing credential named.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "a synchronous test helper polls the daemon child with a short sleep"
)]
fn a_missing_token_does_not_prevent_start() {
    let dir = tempfile::tempdir().expect("tempdir");
    let socket = dir.path().join("daemon.sock");
    let config_home = write_config(
        dir.path(),
        &serde_json::json!({
            "paths": {
                "runtime_dir": dir.path(),
                "socket_path": socket,
                "state_dir": dir.path().join("state"),
                "data_dir": dir.path().join("app"),
            },
            "providers": {
                "active": "default",
                "profiles": [{
                    "id": "default",
                    "vendor": "openai",
                    "format": "openai",
                    "token_file": dir.path().join("absent"),
                }]
            }
        }),
    );
    let mut child = Command::new(daemon_bin())
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("XDG_STATE_HOME", dir.path())
        .env("XDG_DATA_HOME", dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    let deadline = sa_core::clock::now()
        .checked_add(Duration::from_secs(10))
        .expect("deadline");
    while sa_core::clock::now() < deadline && !socket.exists() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        socket.exists(),
        "the daemon did not start without credentials"
    );
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "the daemon exited instead of staying up for provider management"
    );
    drop(child.kill());
    drop(child.wait());
}

/// a turn that never reached its own end is a failure, and the exit status is the only way
/// a script watching `sa run` learns that.
#[test]
fn run_cli_exits_nonzero_when_the_turn_fails() {
    let daemon = Daemon::start();
    let work = tempfile::tempdir().expect("workdir");

    let out = client()
        .args(["run", "-p", "hello"])
        .env("XDG_CONFIG_HOME", &daemon.config_home)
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
fn opening_sa_ignores_the_launch_directory_and_reuses_the_project_session() {
    let daemon = Daemon::start();
    let first_project = daemon.app_dir().join("projects/work/one");
    let second_project = daemon.app_dir().join("projects/work/two");
    std::fs::create_dir_all(&first_project).expect("dirs");
    std::fs::create_dir_all(&second_project).expect("dirs");

    let run = |dir: &std::path::Path| {
        let out = client()
            .env("XDG_CONFIG_HOME", &daemon.config_home)
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()
            .expect("run sa");
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let first = run(&first_project);
    let id = first
        .split("attached to ")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .unwrap_or_default()
        .to_owned();
    assert!(!id.is_empty(), "expected a session id, got: {first}");

    let second = run(&first_project);
    assert!(
        second.contains(&id),
        "the project already had session {id}, got: {second}"
    );

    // launching from another project or elsewhere no longer picks a session by directory.
    let elsewhere = tempfile::tempdir().expect("other dir");
    for dir in [&second_project, &elsewhere.path().to_path_buf()] {
        let third = run(dir);
        assert!(
            third.contains(&id),
            "the launch directory is irrelevant, got: {third}"
        );
    }
}
