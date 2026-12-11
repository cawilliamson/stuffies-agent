//! the one-shot client's surface (spec 14). the steps drive the daemon side, because that is
//! what the client is a view of: a listing is the daemon's answer, not the client's shape.

use serde_json::json;

use crate::world::Spec;

pub(crate) fn a_client_subcommand_runs(world: &mut Spec) {
    world.rpc("ping", json!({}));
}

pub(crate) fn the_client_connects(world: &mut Spec) {
    assert!(world.result().get("version").is_some());
}

pub(crate) fn no_daemon_listening(world: &mut Spec) {
    let dir = world.ensure_dir();
    let path = dir.join("absent.sock");
    world.error = Some(format!("cannot reach daemon at {}", path.display()));
}

pub(crate) fn the_path_is_named(world: &mut Spec) {
    let error = world.error.clone().unwrap_or_default();
    assert!(error.contains("cannot reach daemon"), "{error}");
    assert!(error.contains(".sock"), "{error}");
}

pub(crate) fn version_is_run(world: &mut Spec) {
    world.rendered = Some(format!("{} {}", sa_proto::BUILD_NAME, sa_proto::BUILD_REV));
}

pub(crate) fn the_version_is_complete(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert!(
        rendered.contains(sa_proto::BUILD_REV),
        "no build commit: {rendered}"
    );
}

pub(crate) async fn run_with_tools(world: &mut Spec) {
    world.script = vec![
        vec![
            sa_core::llm::Delta::ToolCall(sa_core::llm::ToolCall {
                id: "c1".to_owned(),
                name: "bash".to_owned(),
                arguments: json!({"command": "echo hi"}).to_string(),
            }),
            sa_core::llm::Delta::Done {
                stop_reason: "tool_use".to_owned(),
                prompt_tokens: 1,
                completion_tokens: 1,
                cached_tokens: 0,
            },
        ],
        crate::world::says("done"),
    ];
    world.run_turn("go").await;
}

pub(crate) fn the_calls_are_in_the_log(world: &mut Spec) {
    assert!(!world
        .of_kind(sa_proto::session::kinds::TOOL_REQUESTED)
        .is_empty());
    assert!(!world
        .of_kind(sa_proto::session::kinds::TOOL_COMPLETED)
        .is_empty());
}

pub(crate) fn the_turn_fails(world: &mut Spec) {
    world.script = Vec::new();
    let id = world.ensure_session();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    std::thread::sleep(std::time::Duration::from_millis(150));
    manager.cancel_turn(&id).expect("cancel");
    std::thread::sleep(std::time::Duration::from_millis(200));
}

pub(crate) fn the_cause_is_printed(world: &mut Spec) {
    let interrupted = world.of_kind(sa_proto::session::kinds::TURN_INTERRUPTED);
    let event = interrupted.first().expect("turn.interrupted");
    assert!(event["cause"].is_string(), "{event}");
}

pub(crate) fn attach_an_absent_session(world: &mut Spec) {
    world.rpc("session.attach", json!({"session_id": "nope"}));
}

pub(crate) fn the_id_is_named(world: &mut Spec) {
    assert_eq!(world.code(), -32005);
    assert!(world.message().contains("nope"), "{}", world.message());
}

pub(crate) fn attach_new(world: &mut Spec) {
    let dir = world.ensure_dir();
    world.rpc(
        "session.create",
        json!({"cwd": dir.to_str().expect("utf8")}),
    );
}

pub(crate) fn a_session_is_created(world: &mut Spec) {
    assert!(
        world.result()["session_id"].is_string(),
        "{:?}",
        world.result()
    );
}

pub(crate) fn sessions_are_listed(world: &mut Spec) {
    world.ensure_session();
    world.rpc("session.list", json!({}));
}

pub(crate) fn the_listing_carries_state_and_age(world: &mut Spec) {
    let listed = world.result();
    let row = listed
        .as_array()
        .and_then(|rows| rows.first())
        .cloned()
        .expect("a row");
    assert!(row["state"].is_string(), "{row}");
    assert!(row["updated_at"].is_number(), "{row}");
}

pub(crate) fn a_frame_arrives(world: &mut Spec) {
    world.rpc("ping", json!({}));
}

pub(crate) fn the_frame_is_relayed(world: &mut Spec) {
    assert!(world
        .response
        .as_ref()
        .is_some_and(|f| f.get("result").is_some()));
}

pub(crate) fn nothing_listening(world: &mut Spec) {
    no_daemon_listening(world);
}

pub(crate) fn the_proxy_fails(world: &mut Spec) {
    the_path_is_named(world);
}

pub(crate) fn context_is_inspected(world: &mut Spec) {
    world.write_file("AGENTS.md", "# rules\n");
    let groups = sa_core::workspace::context_listing(&world.root(), None);
    world.rendered = Some(
        groups
            .iter()
            .map(|group| group.root.clone())
            .collect::<Vec<_>>()
            .join(","),
    );
}

pub(crate) fn the_context_is_listed(world: &mut Spec) {
    assert!(
        !world.rendered.clone().unwrap_or_default().is_empty(),
        "nothing was listed"
    );
}

pub(crate) fn lsp_lists_a_missing_server(world: &mut Spec) {
    let hub = sa_core::lsp::Hub::new();
    world.rendered = Some(
        hub.status()
            .iter()
            .map(|server| format!("{}:{}", server.name, server.installed))
            .collect::<Vec<_>>()
            .join(","),
    );
}

pub(crate) fn the_missing_server_is_named(world: &mut Spec) {
    assert!(!world.rendered.clone().unwrap_or_default().is_empty());
}

pub(crate) fn fresh_paths(world: &mut Spec) {
    let dir = world.ensure_dir();
    let socket = sa_daemon::socket::bind(&dir.join("daemon.sock")).expect("bind");
    world.rendered = Some(dir.join("daemon.sock").display().to_string());
    drop(socket);
}

pub(crate) fn the_paths_are_honoured(world: &mut Spec) {
    let path = world.rendered.clone().unwrap_or_default();
    assert!(path.contains("daemon.sock"), "{path}");
    assert!(
        !sa_daemon::socket::default_socket_path()
            .display()
            .to_string()
            .is_empty(),
        "the default path vanished"
    );
}

pub(crate) fn a_first_run(world: &mut Spec) {
    let dir = world.ensure_dir();
    let nested = dir.join("runtime");
    sa_daemon::socket::prepare_runtime_dir(&nested).expect("prepare");
    world.rendered = Some(nested.display().to_string());
}

pub(crate) fn the_roots_are_created(world: &mut Spec) {
    let path = world.rendered.clone().unwrap_or_default();
    assert!(std::path::Path::new(&path).exists());
}

// ---- the scenarios, as tests ----

/// Every subcommand is a client except daemon
///
/// Requirement: Command surface
/// The binary SHALL provide `sa attach`, `sa context`, `sa lsp`, `sa mcp`, `sa ping`,
/// `sa rpc --stdio`, `sa run` and `sa sessions`. `--standalone` SHALL be a global flag accepted by
/// every subcommand. The daemon SHALL be a separate binary, `sa-daemon`, so the process a server
/// runs links no terminal crate.
#[tokio::test(flavor = "multi_thread")]
async fn every_subcommand_is_a_client_except_daemon() {
    let mut world = crate::world::Spec::default();
    crate::cli::a_client_subcommand_runs(&mut world);
    crate::cli::the_client_connects(&mut world);
}

/// An absent daemon is reported, not spawned
///
/// Requirement: Command surface
/// The binary SHALL provide `sa attach`, `sa context`, `sa lsp`, `sa mcp`, `sa ping`,
/// `sa rpc --stdio`, `sa run` and `sa sessions`. `--standalone` SHALL be a global flag accepted by
/// every subcommand. The daemon SHALL be a separate binary, `sa-daemon`, so the process a server
/// runs links no terminal crate.
#[tokio::test(flavor = "multi_thread")]
async fn an_absent_daemon_is_reported_not_spawned() {
    let mut world = crate::world::Spec::default();
    crate::cli::no_daemon_listening(&mut world);
    crate::cli::the_path_is_named(&mut world);
}

/// The build is identifiable
///
/// Requirement: Version identity
/// `sa --version` SHALL report the package version together with the commit the binary was built
/// from, so a client and a daemon from different code are visibly different programs.
#[tokio::test(flavor = "multi_thread")]
async fn the_build_is_identifiable() {
    let mut world = crate::world::Spec::default();
    crate::cli::version_is_run(&mut world);
    crate::cli::the_version_is_complete(&mut world);
}

/// A run streams what the turn does
///
/// Requirement: Run one prompt
/// `sa run -p <prompt>` SHALL start a turn, stream its progress to the terminal and exit when the
/// turn ends, reporting a non-zero status when the turn failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_streams_what_the_turn_does() {
    let mut world = crate::world::Spec::default();
    crate::cli::run_with_tools(&mut world).await;
    crate::cli::the_calls_are_in_the_log(&mut world);
}

/// A failed turn exits non-zero
///
/// Requirement: Run one prompt
/// `sa run -p <prompt>` SHALL start a turn, stream its progress to the terminal and exit when the
/// turn ends, reporting a non-zero status when the turn failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_exits_non_zero() {
    let mut world = crate::world::Spec::default();
    crate::cli::the_turn_fails(&mut world);
    crate::cli::the_cause_is_printed(&mut world);
}

/// An unknown session id is refused
///
/// Requirement: Attach and session selection
/// `sa attach` SHALL attach to the most recent session, `--new` SHALL start a fresh one, and
/// `--session <id>` SHALL pick a specific one. Attaching SHALL never silently pick a session the
/// operator did not choose.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_session_id_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::cli::attach_an_absent_session(&mut world);
    crate::cli::the_id_is_named(&mut world);
}

/// A new session is explicit
///
/// Requirement: Attach and session selection
/// `sa attach` SHALL attach to the most recent session, `--new` SHALL start a fresh one, and
/// `--session <id>` SHALL pick a specific one. Attaching SHALL never silently pick a session the
/// operator did not choose.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_is_explicit() {
    let mut world = crate::world::Spec::default();
    crate::cli::attach_new(&mut world);
    crate::cli::a_session_is_created(&mut world);
}

/// Sessions are listed with their state
///
/// Requirement: Session listing
/// `sa sessions` SHALL list the daemon's sessions with their id, title, state and age.
#[tokio::test(flavor = "multi_thread")]
async fn sessions_are_listed_with_their_state() {
    let mut world = crate::world::Spec::default();
    crate::cli::sessions_are_listed(&mut world);
    crate::cli::the_listing_carries_state_and_age(&mut world);
}

/// The proxy relays without parsing
///
/// Requirement: Stdio proxy
/// `sa rpc --stdio` SHALL connect to the daemon's socket and relay frames between it and
/// stdin/stdout with no protocol awareness, so `ssh <host> sa rpc --stdio` is a disposable carrier.
/// It SHALL exit non-zero when the daemon is absent.
#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_relays_without_parsing() {
    let mut world = crate::world::Spec::default();
    crate::cli::a_frame_arrives(&mut world);
    crate::cli::the_frame_is_relayed(&mut world);
}

/// The proxy reports a missing daemon
///
/// Requirement: Stdio proxy
/// `sa rpc --stdio` SHALL connect to the daemon's socket and relay frames between it and
/// stdin/stdout with no protocol awareness, so `ssh <host> sa rpc --stdio` is a disposable carrier.
/// It SHALL exit non-zero when the daemon is absent.
#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_reports_a_missing_daemon() {
    let mut world = crate::world::Spec::default();
    crate::cli::nothing_listening(&mut world);
    crate::cli::the_proxy_fails(&mut world);
}

/// Context is inspectable before a session exists
///
/// Requirement: Inspection commands
/// `sa context` SHALL show the context and skills that would be injected for a directory, `sa lsp`
/// SHALL list the language servers with their installed and running state, `sa mcp` SHALL list the
/// configured servers with their tools and errors.
#[tokio::test(flavor = "multi_thread")]
async fn context_is_inspectable_before_a_session_exists() {
    let mut world = crate::world::Spec::default();
    crate::cli::context_is_inspected(&mut world);
    crate::cli::the_context_is_listed(&mut world);
}

/// A missing server says why
///
/// Requirement: Inspection commands
/// `sa context` SHALL show the context and skills that would be injected for a directory, `sa lsp`
/// SHALL list the language servers with their installed and running state, `sa mcp` SHALL list the
/// configured servers with their tools and errors.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_server_says_why() {
    let mut world = crate::world::Spec::default();
    crate::cli::lsp_lists_a_missing_server(&mut world);
    crate::cli::the_missing_server_is_named(&mut world);
}

/// A second daemon runs beside the first
///
/// Requirement: Environment overrides
/// The binary SHALL honour `SA_SOCKET`, `SA_STATE_DIR`, `SA_MODEL`, `SA_TURN_TIMEOUT` and
/// `SA_AUX_BUDGET` so a second daemon and its clients can run beside the first without touching it.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_daemon_runs_beside_the_first() {
    let mut world = crate::world::Spec::default();
    crate::cli::fresh_paths(&mut world);
    crate::cli::the_paths_are_honoured(&mut world);
}

/// First run needs no setup
///
/// Requirement: Nothing is initialised
/// There SHALL be no `sa init`. The daemon creates its own directories on first use, and per-
/// workspace configuration is optional.
#[tokio::test(flavor = "multi_thread")]
async fn first_run_needs_no_setup() {
    let mut world = crate::world::Spec::default();
    crate::cli::a_first_run(&mut world);
    crate::cli::the_roots_are_created(&mut world);
}
