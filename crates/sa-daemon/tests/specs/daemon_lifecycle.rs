//! the daemon's life: binding, permissions, recovery and standalone.

use serde_json::json;

use crate::world::Spec;

fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777
}

pub(crate) fn the_daemon_has_bound(world: &mut Spec) {
    let dir = world.ensure_dir();
    sa_daemon::socket::bind(&dir.join("daemon.sock")).expect("bind");
    world.rendered = Some(format!(
        "{:o}:{:o}",
        mode(&dir.join("daemon.sock")),
        mode(&dir)
    ));
}

pub(crate) fn the_modes_are_private(world: &mut Spec) {
    let rendered = world.rendered.clone().expect("a bind step comes first");
    let (socket, dir) = rendered.split_once(':').expect("socket:dir");
    assert_eq!(socket, "600", "the socket is not private");
    assert_eq!(dir, "700", "the directory is not private");
}

pub(crate) fn a_socket_in_a_missing_directory(world: &mut Spec) {
    let dir = world.ensure_dir();
    let nested = dir.join("runtime/nested");
    let socket = sa_daemon::socket::bind(&nested.join("daemon.sock")).expect("bind");
    world.rendered = Some(mode(nested.as_path()).to_string());
    let _ = socket;
}

pub(crate) fn the_directory_is_created(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("448"));
}

pub(crate) fn a_second_daemon(world: &mut Spec) {
    let dir = world.ensure_dir();
    let first = sa_daemon::socket::bind(&dir.join("daemon.sock")).expect("first bind");
    world.error = Some(match sa_daemon::socket::bind(&dir.join("daemon.sock")) {
        Ok(_) => "bound anyway".to_owned(),
        Err(err) => err.to_string(),
    });
    drop(first);
}

pub(crate) fn the_address_is_in_use(world: &mut Spec) {
    let error = world.error.clone().unwrap_or_default();
    assert!(
        error.contains("another daemon is listening") || error.contains("AddrInUse"),
        "{error}"
    );
}

pub(crate) fn a_stale_socket_file(world: &mut Spec) {
    use std::os::unix::fs::FileTypeExt as _;
    let dir = world.ensure_dir();
    let path = dir.join("daemon.sock");
    std::fs::write(&path, "").expect("stale");
    sa_daemon::socket::bind(&path).expect("bind over a stale file");
    let replaced = std::fs::metadata(&path).is_ok_and(|meta| meta.file_type().is_socket());
    world.rendered = Some(replaced.to_string());
}

pub(crate) fn the_stale_file_is_replaced(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        Some("true"),
        "the stale file was not replaced by a listening socket"
    );
}

pub(crate) fn a_foreign_uid(world: &mut Spec) {
    // the check is a comparison against the daemon's own uid; the error names both.
    let own = nix::unistd::geteuid().as_raw();
    world.rendered = Some(
        sa_core::peer::check_uid(own, own.saturating_add(1))
            .map_or_else(|err| err.to_string(), |()| "allowed".to_owned()),
    );
}

pub(crate) fn the_peer_is_refused(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert_ne!(
        rendered.as_str(),
        "allowed",
        "a peer with another uid was accepted"
    );
    let own = nix::unistd::geteuid().as_raw();
    assert!(
        rendered.contains(&own.to_string()),
        "the daemon's own uid is not named: {rendered}"
    );
    assert!(
        rendered.contains(&own.saturating_add(1).to_string()),
        "the peer's uid is not named: {rendered}"
    );
}

pub(crate) fn a_daemon_dies_mid_turn(world: &mut Spec) {
    world.ensure_session();
    world.record(
        sa_proto::session::kinds::TURN_STARTED,
        json!({"turn_id": "t1", "prompt": "go"}),
    );
    world.record(
        sa_proto::session::kinds::TOOL_REQUESTED,
        json!({"turn_id": "t1", "call_id": "c1", "name": "shell"}),
    );
    // recovery closes what the dead daemon left open.
    world.ensure_manager().recover().expect("recover");
}

pub(crate) fn the_turn_is_closed_out(world: &mut Spec) {
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TURN_INTERRUPTED)
            .is_empty(),
        "the turn was left open"
    );
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TOOL_FAILED)
            .is_empty(),
        "the call was left open"
    );
}

pub(crate) fn the_log_is_scanned(world: &mut Spec) {
    world.ensure_session();
    world.record(
        sa_proto::session::kinds::TURN_STARTED,
        json!({"turn_id": "t1", "prompt": "go"}),
    );
    world.record(
        sa_proto::session::kinds::TOOL_REQUESTED,
        json!({"turn_id": "t1", "call_id": "c1", "name": "shell"}),
    );
    world.ensure_manager().recover().expect("recover");
    let pending = world
        .ensure_manager()
        .store()
        .open_turns()
        .expect("open turns");
    let counts: Vec<String> = pending
        .iter()
        .map(|turn| turn.pending_calls.len().to_string())
        .collect();
    world.rendered = Some(if counts.is_empty() {
        "0".to_owned()
    } else {
        counts.join(",")
    });
}

pub(crate) fn there_are_no_orphans(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("0"));
}

pub(crate) fn a_turn_after_recovery(world: &mut Spec) {
    let id = world.ensure_session();
    world.set_state(sa_proto::session::SessionState::Interrupted);
    world.script = vec![crate::world::says("carried on")];
    world.rpc("turn.start", json!({"session_id": id, "prompt": "go"}));
    // the state event comes from the call, not from the turn.
}

pub(crate) fn the_state_moves_back(world: &mut Spec) {
    let states = world.of_kind(sa_proto::session::kinds::SESSION_STATE);
    assert!(
        states.iter().any(|event| event["state"] == json!("active")),
        "{states:?}"
    );
}

pub(crate) fn a_detached_turn(world: &mut Spec) {
    world.script = vec![crate::world::says("done")];
    let id = world.ensure_session();
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    world.rendered = Some("detached".to_owned());
}

pub(crate) async fn the_detached_turn_completes(world: &mut Spec) {
    for _ in 0..300 {
        if !world
            .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
            .is_empty()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the detached turn never finished");
}

pub(crate) async fn a_standalone_run(world: &mut Spec) {
    let root = world.ensure_dir();
    let cfg = sa_daemon::Config::at(&root);
    let provider: std::sync::Arc<dyn sa_core::llm::Provider> =
        std::sync::Arc::new(sa_core::test_model::ScriptedProvider::new(Vec::new()));
    let stream = sa_daemon::standalone(cfg, provider)
        .await
        .expect("standalone backend");
    drop(stream);
    world.rendered = Some(root.display().to_string());
}

pub(crate) fn nothing_survives(world: &mut Spec) {
    let root = std::path::PathBuf::from(world.rendered.clone().expect("a standalone step"));
    assert!(
        !root.join("state/sa.db").exists(),
        "standalone wrote a database"
    );
    assert!(
        !root.join("run/daemon.sock").exists(),
        "standalone bound the daemon socket"
    );
}

pub(crate) async fn standalone_beside_a_daemon(world: &mut Spec) {
    let root = world.ensure_dir();
    let cfg = sa_daemon::Config::at(&root);
    let running = sa_daemon::socket::bind(&cfg.socket_path).expect("bind");
    let provider: std::sync::Arc<dyn sa_core::llm::Provider> =
        std::sync::Arc::new(sa_core::test_model::ScriptedProvider::new(Vec::new()));
    let stream = sa_daemon::standalone(cfg, provider)
        .await
        .expect("standalone backend");
    drop(stream);
    drop(running);
    world.rendered = Some(root.join("run/daemon.sock").display().to_string());
}

pub(crate) fn the_daemon_is_undisturbed(world: &mut Spec) {
    use std::os::unix::fs::FileTypeExt as _;
    let path = world.rendered.clone().expect("a socket step comes first");
    let meta = std::fs::metadata(&path).expect("the daemon socket");
    assert!(meta.file_type().is_socket(), "the daemon socket went away");
}

/// the names in a directory, sorted, so a before and an after can be compared.
fn listing(dir: &std::path::Path) -> String {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read the directory")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names.join(",")
}

/// a standalone run of a whole turn, over a state directory that already holds a file.
pub(crate) async fn a_standalone_turn(world: &mut Spec) {
    let root = world.ensure_dir();
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("state dir");
    std::fs::write(state.join("efforts.json"), "{}").expect("seed the effort cache");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");

    let cfg = sa_daemon::Config::at(&root);
    let provider: std::sync::Arc<dyn sa_core::llm::Provider> =
        std::sync::Arc::new(sa_core::test_model::ScriptedProvider::new(vec![
            crate::world::says("done"),
        ]));
    let stream = sa_daemon::standalone(cfg, provider)
        .await
        .expect("standalone backend");
    let mut client = sa_client::Client::from_stream(stream);
    client.handshake("spec").await.expect("handshake");
    let created = client
        .call(
            "session.create",
            json!({"cwd": workspace.display().to_string(), "title": "t"}),
        )
        .await
        .expect("session.create");
    let id = created["session_id"].as_str().expect("session id");
    client
        .call("events.subscribe", json!({"session_id": id, "from_seq": 0}))
        .await
        .expect("events.subscribe");
    client
        .call(
            "turn.start",
            json!({"session_id": id, "prompt": "go", "detach": true}),
        )
        .await
        .expect("turn.start");

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut checkpointed = false;
    loop {
        let frame = tokio::time::timeout_at(deadline, client.next_notification())
            .await
            .expect("the turn ended")
            .expect("a frame");
        if frame["method"] != "event" {
            continue;
        }
        match frame["params"]["kind"].as_str().unwrap_or_default() {
            "checkpoint" => checkpointed = true,
            "turn.completed" => break,
            _ => {}
        }
    }
    // the checkpoint is the thing that proves the run wrote somewhere, so it must have
    // happened and it must not have landed in the state directory.
    world.rendered = Some(format!("{}:{checkpointed}", listing(&state)));
}

pub(crate) fn the_state_directory_is_untouched(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        Some("efforts.json:true"),
        "the run wrote into the state directory, or never checkpointed"
    );
    let root = world.root();
    let cache = std::fs::read_to_string(root.join("state/efforts.json")).expect("the cache");
    assert_eq!(cache, "{}", "the run rewrote what it read");
    assert!(
        !root.join("state/checkpoints").exists() && !root.join("state/spill").exists(),
        "the run kept a checkpoint or spilled output in the state directory"
    );
}

// ---- the scenarios, as tests ----

/// The socket and its directory are private
///
/// Requirement: Socket binding and permissions
/// The daemon SHALL bind a unix socket at `$XDG_RUNTIME_DIR/stuffies-agent/daemon.sock`, with
/// `SA_SOCKET` overriding the path. The containing directory SHALL be created or corrected to mode
/// `0700` and the socket SHALL be mode `0600`.
#[tokio::test(flavor = "multi_thread")]
async fn the_socket_and_its_directory_are_private() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::the_daemon_has_bound(&mut world);
    crate::daemon_lifecycle::the_modes_are_private(&mut world);
}

/// A custom socket path still gets a private directory
///
/// Requirement: Socket binding and permissions
/// The daemon SHALL bind a unix socket at `$XDG_RUNTIME_DIR/stuffies-agent/daemon.sock`, with
/// `SA_SOCKET` overriding the path. The containing directory SHALL be created or corrected to mode
/// `0700` and the socket SHALL be mode `0600`.
#[tokio::test(flavor = "multi_thread")]
async fn a_custom_socket_path_still_gets_a_private_directory() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_socket_in_a_missing_directory(&mut world);
    crate::daemon_lifecycle::the_directory_is_created(&mut world);
}

/// A second daemon refuses the socket
///
/// Requirement: Live daemon is never displaced
/// A second daemon SHALL refuse to bind when the socket is already served by a live daemon, and
/// SHALL replace a socket left behind by a dead one.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_daemon_refuses_the_socket() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_second_daemon(&mut world);
    crate::daemon_lifecycle::the_address_is_in_use(&mut world);
}

/// A stale socket is replaced
///
/// Requirement: Live daemon is never displaced
/// A second daemon SHALL refuse to bind when the socket is already served by a live daemon, and
/// SHALL replace a socket left behind by a dead one.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_socket_is_replaced() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_stale_socket_file(&mut world);
    crate::daemon_lifecycle::the_stale_file_is_replaced(&mut world);
}

/// A foreign uid is refused before its first frame
///
/// Requirement: Peer credentials
/// Every accepted connection SHALL have its peer uid read before a single frame is read, and SHALL
/// be rejected with `-32001` when that uid differs from the daemon's effective uid.
#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_uid_is_refused_before_its_first_frame() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_foreign_uid(&mut world);
    crate::daemon_lifecycle::the_peer_is_refused(&mut world);
}

/// A restart closes every open turn
///
/// Requirement: Startup recovery
/// On start the daemon SHALL scan for sessions with an open turn and, for each, append
/// `tool.failed` with class `interrupted` for every tool call that never got a terminal event, then
/// append `turn.interrupted` with cause `daemon_restart`, and set the session state to
/// `interrupted`. No tool call SHALL be retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_restart_closes_every_open_turn() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_daemon_dies_mid_turn(&mut world);
    crate::daemon_lifecycle::the_turn_is_closed_out(&mut world);
}

/// Recovery pairs every request with a terminal event
///
/// Requirement: Startup recovery
/// On start the daemon SHALL scan for sessions with an open turn and, for each, append
/// `tool.failed` with class `interrupted` for every tool call that never got a terminal event, then
/// append `turn.interrupted` with cause `daemon_restart`, and set the session state to
/// `interrupted`. No tool call SHALL be retried.
#[tokio::test(flavor = "multi_thread")]
async fn recovery_pairs_every_request_with_a_terminal_event() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::the_log_is_scanned(&mut world);
    crate::daemon_lifecycle::there_are_no_orphans(&mut world);
}

/// The recovered session can take a new turn
///
/// Requirement: Startup recovery
/// On start the daemon SHALL scan for sessions with an open turn and, for each, append
/// `tool.failed` with class `interrupted` for every tool call that never got a terminal event, then
/// append `turn.interrupted` with cause `daemon_restart`, and set the session state to
/// `interrupted`. No tool call SHALL be retried.
#[tokio::test(flavor = "multi_thread")]
async fn the_recovered_session_can_take_a_new_turn() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_turn_after_recovery(&mut world);
    crate::daemon_lifecycle::the_state_moves_back(&mut world);
}

/// A detached turn finishes with nobody watching
///
/// Requirement: The daemon outlives its clients
/// The daemon SHALL NOT exit because its last client disconnected, and SHALL keep a detached turn
/// running with no client attached.
#[tokio::test(flavor = "multi_thread")]
async fn a_detached_turn_finishes_with_nobody_watching() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_detached_turn(&mut world);
    crate::daemon_lifecycle::the_detached_turn_completes(&mut world).await;
}

/// Standalone writes no state
///
/// Requirement: Standalone backend
/// `sa --standalone <command>` SHALL run the backend inside the client process over a `socketpair`.
/// It SHALL NOT bind a socket, contact a running daemon, or open the on-disk database: its store is
/// in memory and nothing outlives the run. It SHALL NOT write to the state directory: what it needs
/// to write as it goes SHALL live in a temporary directory removed with the run, and what it reads
/// from the state directory SHALL be left as it was.
#[tokio::test(flavor = "multi_thread")]
async fn standalone_writes_no_state() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_standalone_run(&mut world).await;
    crate::daemon_lifecycle::nothing_survives(&mut world);
}

/// Standalone ignores a running daemon
///
/// Requirement: Standalone backend
/// `sa --standalone <command>` SHALL run the backend inside the client process over a `socketpair`.
/// It SHALL NOT bind a socket, contact a running daemon, or open the on-disk database: its store is
/// in memory and nothing outlives the run. It SHALL NOT write to the state directory: what it needs
/// to write as it goes SHALL live in a temporary directory removed with the run, and what it reads
/// from the state directory SHALL be left as it was.
#[tokio::test(flavor = "multi_thread")]
async fn standalone_ignores_a_running_daemon() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::standalone_beside_a_daemon(&mut world).await;
    crate::daemon_lifecycle::the_daemon_is_undisturbed(&mut world);
}

/// Standalone leaves the state directory as it found it
///
/// Requirement: Standalone backend
/// `sa --standalone <command>` SHALL run the backend inside the client process over a `socketpair`.
/// It SHALL NOT bind a socket, contact a running daemon, or open the on-disk database: its store is
/// in memory and nothing outlives the run. It SHALL NOT write to the state directory: what it needs
/// to write as it goes SHALL live in a temporary directory removed with the run, and what it reads
/// from the state directory SHALL be left as it was.
#[tokio::test(flavor = "multi_thread")]
async fn standalone_leaves_the_state_directory_as_it_found_it() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_standalone_turn(&mut world).await;
    crate::daemon_lifecycle::the_state_directory_is_untouched(&mut world);
}
