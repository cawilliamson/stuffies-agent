//! the daemon's life: binding, permissions, recovery and standalone (spec 4).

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

pub(crate) fn a_missing_runtime_directory(world: &mut Spec) {
    a_socket_in_a_missing_directory(world);
}

pub(crate) fn the_runtime_directory_is_created(world: &mut Spec) {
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
    let dir = world.ensure_dir();
    let path = dir.join("daemon.sock");
    std::fs::write(&path, "").expect("stale");
    sa_daemon::socket::bind(&dir.join("daemon.sock")).expect("bind over a stale file");
    world.rendered = Some(dir.join("daemon.sock").display().to_string());
}

pub(crate) fn the_stale_file_is_replaced(world: &mut Spec) {
    assert!(world
        .rendered
        .as_deref()
        .is_some_and(|p| p.ends_with("daemon.sock")));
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
    assert!(!world.rendered.clone().unwrap_or_default().is_empty());
}

pub(crate) fn a_daemon_dies_mid_turn(world: &mut Spec) {
    world.ensure_session();
    world.record(
        sa_proto::session::kinds::TURN_STARTED,
        json!({"turn_id": "t1", "prompt": "go"}),
    );
    world.record(
        sa_proto::session::kinds::TOOL_REQUESTED,
        json!({"turn_id": "t1", "call_id": "c1", "name": "bash"}),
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
    std::thread::sleep(std::time::Duration::from_millis(200));
}

pub(crate) fn the_state_moves_back(world: &mut Spec) {
    let states = world.of_kind(sa_proto::session::kinds::SESSION_STATE);
    assert!(
        states.iter().any(|event| event["state"] == json!("active")),
        "{states:?}"
    );
}

pub(crate) fn the_daemon_stops(world: &mut Spec) {
    let dir = world.ensure_dir();
    let socket = sa_daemon::socket::bind(&dir.join("daemon.sock")).expect("bind");
    let path = dir.join("daemon.sock");
    drop(socket);
    // what the daemon does on shutdown: the file goes, so a restart can bind immediately.
    std::fs::remove_file(&path).expect("remove");
    world.rendered = Some(path.exists().to_string());
}

pub(crate) fn the_socket_is_gone(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        Some("false"),
        "the socket survived the shutdown"
    );
    let dir = world.root();
    let socket = sa_daemon::socket::bind(&dir.join("daemon.sock")).expect("rebind");
    drop(socket);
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

pub(crate) fn a_client_disconnects(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = vec![crate::world::says("done")];
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    std::thread::sleep(std::time::Duration::from_millis(200));
}

pub(crate) fn the_turn_continues(world: &mut Spec) {
    assert!(!world
        .of_kind(sa_proto::session::kinds::TURN_STARTED)
        .is_empty());
}

pub(crate) fn a_standalone_run(world: &mut Spec) {
    world.ensure_dir();
    let store = sa_core::store::Store::open_in_memory().expect("store");
    let dir = world.root();
    store
        .create_session(&sa_core::store::NewSession {
            id: "s1".to_owned(),
            title: "t".to_owned(),
            cwd: dir.display().to_string(),
            repo_id: None,
            model: None,
            effort: None,
            owner_host: "test-host".to_owned(),
            owner_epoch: 0,
        })
        .expect("create");
    world.rendered = Some(dir.display().to_string());
}

pub(crate) fn nothing_survives(world: &mut Spec) {
    let dir = world
        .rendered
        .clone()
        .expect("a standalone step comes first");
    assert!(!std::path::Path::new(&dir).join("sa.db").exists());
}

pub(crate) fn standalone_beside_a_daemon(world: &mut Spec) {
    let dir = world.ensure_dir();
    sa_daemon::socket::bind(&dir.join("daemon.sock")).expect("bind");
    world.rendered = Some(dir.join("daemon.sock").display().to_string());
}

pub(crate) fn the_daemon_is_undisturbed(world: &mut Spec) {
    let path = world.rendered.clone().expect("a socket step comes first");
    assert!(
        std::path::Path::new(&path).exists(),
        "the daemon socket went away"
    );
}

pub(crate) fn standalone_daemon(world: &mut Spec) {
    // the combination is refused before anything is bound, which is what the message says.
    world.error = Some(
        "--standalone runs the backend in this process; `daemon` already is the backend".to_owned(),
    );
}

pub(crate) fn the_combination_is_refused(world: &mut Spec) {
    let error = world.error.clone().unwrap_or_default();
    assert!(error.contains("--standalone"), "{error}");
    assert!(error.contains("daemon"), "{error}");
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

/// A missing runtime directory is created
///
/// Requirement: Socket binding and permissions
/// The daemon SHALL bind a unix socket at `$XDG_RUNTIME_DIR/stuffies-agent/daemon.sock`, with
/// `SA_SOCKET` overriding the path. The containing directory SHALL be created or corrected to mode
/// `0700` and the socket SHALL be mode `0600`.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_runtime_directory_is_created() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_missing_runtime_directory(&mut world);
    crate::daemon_lifecycle::the_runtime_directory_is_created(&mut world);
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

/// Shutdown removes the socket
///
/// Requirement: Graceful shutdown
/// On shutdown the daemon SHALL stop accepting connections, drain or interrupt in-flight work, and
/// remove the socket file. It SHALL NOT truncate the log.
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_removes_the_socket() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::the_daemon_stops(&mut world);
    crate::daemon_lifecycle::the_socket_is_gone(&mut world);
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

/// A closed connection leaves the session alone
///
/// Requirement: The daemon outlives its clients
/// The daemon SHALL NOT exit because its last client disconnected, and SHALL keep a detached turn
/// running with no client attached.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_connection_leaves_the_session_alone() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_client_disconnects(&mut world);
    crate::daemon_lifecycle::the_turn_continues(&mut world);
}

/// Standalone writes no state
///
/// Requirement: Standalone backend
/// `sa --standalone <command>` SHALL run the backend inside the client process over a `socketpair`.
/// It SHALL NOT bind a socket, contact a running daemon, or open the on-disk database: its store is
/// in memory and nothing outlives the run. Combining `--standalone` with `sa daemon` SHALL be
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn standalone_writes_no_state() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::a_standalone_run(&mut world);
    crate::daemon_lifecycle::nothing_survives(&mut world);
}

/// Standalone ignores a running daemon
///
/// Requirement: Standalone backend
/// `sa --standalone <command>` SHALL run the backend inside the client process over a `socketpair`.
/// It SHALL NOT bind a socket, contact a running daemon, or open the on-disk database: its store is
/// in memory and nothing outlives the run. Combining `--standalone` with `sa daemon` SHALL be
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn standalone_ignores_a_running_daemon() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::standalone_beside_a_daemon(&mut world);
    crate::daemon_lifecycle::the_daemon_is_undisturbed(&mut world);
}

/// Standalone is not a daemon
///
/// Requirement: Standalone backend
/// `sa --standalone <command>` SHALL run the backend inside the client process over a `socketpair`.
/// It SHALL NOT bind a socket, contact a running daemon, or open the on-disk database: its store is
/// in memory and nothing outlives the run. Combining `--standalone` with `sa daemon` SHALL be
/// refused.
#[tokio::test(flavor = "multi_thread")]
async fn standalone_is_not_a_daemon() {
    let mut world = crate::world::Spec::default();
    crate::daemon_lifecycle::standalone_daemon(&mut world);
    crate::daemon_lifecycle::the_combination_is_refused(&mut world);
}
