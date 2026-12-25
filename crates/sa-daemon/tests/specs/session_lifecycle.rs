//! a session's life: creation, listing, attach, rename, delete, restore.

use serde_json::json;

use crate::world::Spec;
use sa_proto::session::SessionState;

pub(crate) fn a_session_is_created_for_a_directory(world: &mut Spec) {
    let id = world.ensure_session();
    world.rendered = Some(id);
}

pub(crate) fn the_created_event_is_complete(world: &mut Spec) {
    let created = world.of_kind(sa_proto::session::kinds::SESSION_CREATED);
    let event = created.first().expect("session.created");
    assert!(
        event["cwd"]
            .as_str()
            .is_some_and(|cwd| cwd.starts_with('/')),
        "{event}"
    );
    assert_eq!(event["owner"]["epoch"], json!(0), "{event}");
    assert!(
        event["title"].as_str().is_some_and(|t| !t.is_empty()),
        "{event}"
    );
}

pub(crate) fn a_session_with_a_title(world: &mut Spec) {
    let dir = world.ensure_dir();
    let id = world
        .ensure_manager()
        .create_session(dir.to_str().expect("utf8"), Some("mine".to_owned()), "test")
        .expect("create")
        .session_id;
    world.session = Some(id);
}

pub(crate) fn the_title_is_exact(world: &mut Spec) {
    let created = world.of_kind(sa_proto::session::kinds::SESSION_CREATED);
    let event = created.first().expect("session.created");
    assert_eq!(event["title"], json!("mine"));
    assert_eq!(event["titled"], json!(true));
}

/// whether a connection was told the session set changed.
fn announced(mut rx: tokio::sync::mpsc::Receiver<serde_json::Value>) -> bool {
    while let Ok(frame) = rx.try_recv() {
        if frame["method"] == "sessions.changed" {
            return true;
        }
    }
    false
}

pub(crate) fn two_clients_are_connected(world: &mut Spec) {
    let manager = world.ensure_manager();
    let (_, one) = manager.register_connection().expect("a connection");
    let (_, two) = manager.register_connection().expect("a connection");
    let dir = world.ensure_dir();
    manager
        .create_session(dir.to_str().expect("utf8"), None, "test")
        .expect("create");
    world.rendered = Some(format!("{}:{}", announced(one), announced(two)));
}

pub(crate) fn both_receive_the_change(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        Some("true:true"),
        "a window was not told the session set changed"
    );
}

pub(crate) fn a_turn_on_a_relocated_session(world: &mut Spec) {
    let id = world.ensure_session();
    world.set_state(SessionState::Relocated);
    world.rpc("turn.start", json!({"session_id": id, "prompt": "go"}));
}

pub(crate) fn the_relocated_turn_is_refused(world: &mut Spec) {
    assert_eq!(world.code(), -32006);
    assert!(world.message().contains("relocated"), "{}", world.message());
}

pub(crate) fn a_turn_on_an_interrupted_session(world: &mut Spec) {
    let id = world.ensure_session();
    world.set_state(SessionState::Interrupted);
    world.script = vec![crate::world::says("carried on")];
    world.rpc("turn.start", json!({"session_id": id, "prompt": "go"}));
}

pub(crate) fn the_session_returns_to_active(world: &mut Spec) {
    // the state event is appended by `turn.start` itself, before the turn's task starts, so
    // the record is there by the time the call returned.
    let states = world.of_kind(sa_proto::session::kinds::SESSION_STATE);
    assert!(
        states.iter().any(|event| event["state"] == json!("active")),
        "{states:?}"
    );
}

pub(crate) fn a_deleted_session_is_listed(world: &mut Spec) {
    let id = world.ensure_session();
    world.ensure_manager().delete_session(&id).expect("delete");
    world.rpc("session.list", json!({}));
}

pub(crate) fn the_deleted_session_is_absent(world: &mut Spec) {
    let listed = world.result();
    let id = world.session.clone().expect("a session");
    let found = listed
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["id"] == json!(id)));
    assert!(!found, "a deleted session was listed");
}

pub(crate) fn two_sessions_are_listed(world: &mut Spec) {
    let dir = world.ensure_dir();
    let manager = world.ensure_manager();
    for name in ["a", "b"] {
        let sub = dir.join(name);
        std::fs::create_dir_all(&sub).expect("mkdir");
        manager
            .create_session(sub.to_str().expect("utf8"), None, "test")
            .expect("create");
    }
    world.rpc("session.list", json!({}));
}

pub(crate) fn each_carries_its_times(world: &mut Spec) {
    let listed = world.result();
    for row in listed.as_array().expect("rows") {
        assert!(row["created_at"].is_number(), "{row}");
        assert!(row["updated_at"].is_number(), "{row}");
    }
}

pub(crate) fn two_clients_attach(world: &mut Spec) {
    let id = world.ensure_session();
    let manager = world.ensure_manager();
    let one = manager.attach(&id, 0, 500).expect("attach");
    let two = manager.attach(&id, 0, 500).expect("attach");
    world.rendered = Some(format!(
        "{}:{}:{}:{}",
        one.session.id,
        two.session.id,
        one.events.len(),
        two.events.len()
    ));
}

pub(crate) fn both_get_the_history(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    let mut parts = rendered.split(':');
    let one = parts.next().expect("one id");
    let two = parts.next().expect("two ids");
    let first: usize = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    let second: usize = parts.next().and_then(|n| n.parse().ok()).unwrap_or(0);
    assert_eq!(one, two, "two clients opened different sessions");
    assert!(first > 0, "the session has no history to attach to");
    assert_eq!(first, second, "the clients were given different histories");
}

pub(crate) async fn a_turn_with_a_subscriber(world: &mut Spec) {
    let manager = world.ensure_manager();
    let id = world.ensure_session();
    let (conn, mut rx) = manager.register_connection().expect("a connection");
    manager.subscribe(conn, &id, Vec::new()).expect("subscribe");
    world.script = vec![crate::world::says("hi")];
    world.run_turn("go").await;
    let mut kinds = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if frame["method"] == "event" {
            if let Some(kind) = frame["params"]["kind"].as_str() {
                kinds.push(kind.to_owned());
            }
        }
    }
    world.rendered = Some(kinds.join(","));
}

pub(crate) fn the_second_receives_the_events(world: &mut Spec) {
    let kinds = world.rendered.clone().unwrap_or_default();
    assert!(
        kinds.split(',').any(|kind| kind == "turn.started"),
        "the subscriber was not told the turn started: {kinds}"
    );
    assert!(
        kinds.split(',').any(|kind| kind == "turn.completed"),
        "the subscriber was not told the turn ended: {kinds}"
    );
}

pub(crate) fn a_subscribed_rename(world: &mut Spec) {
    let manager = world.ensure_manager();
    let id = world.ensure_session();
    let (conn, mut rx) = manager.register_connection().expect("a connection");
    manager.subscribe(conn, &id, Vec::new()).expect("subscribe");
    manager.rename_session(&id, "renamed").expect("rename");
    let mut pushed = false;
    while let Ok(frame) = rx.try_recv() {
        if frame["method"] == "event"
            && frame["params"]["kind"] == "session.renamed"
            && frame["params"]["payload"]["title"] == "renamed"
        {
            pushed = true;
        }
    }
    world.rendered = Some(pushed.to_string());
}

pub(crate) fn the_rename_is_recorded(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        Some("true"),
        "the rename was not pushed to the subscriber"
    );
    let renamed = world.of_kind(sa_proto::session::kinds::SESSION_RENAMED);
    let event = renamed.first().expect("session.renamed");
    assert_eq!(event["title"], json!("renamed"));
}

pub(crate) fn a_missing_directory(world: &mut Spec) {
    let id = world.ensure_session();
    world.rpc(
        "session.cwd",
        json!({"session_id": id, "cwd": "/definitely/not/here"}),
    );
}

pub(crate) fn the_move_is_refused(world: &mut Spec) {
    assert_eq!(world.code(), -32602);
    let id = world.session.clone().expect("a session");
    let row = world
        .ensure_manager()
        .store()
        .get_session(&id)
        .expect("get")
        .expect("a session");
    assert_ne!(row.cwd, "/definitely/not/here");
}

pub(crate) fn a_session_moves(world: &mut Spec) {
    let id = world.ensure_session();
    let target = world.ensure_dir().join("moved");
    std::fs::create_dir_all(&target).expect("mkdir");
    world.rpc(
        "session.cwd",
        json!({"session_id": id, "cwd": target.to_str().expect("utf8")}),
    );
}

pub(crate) fn the_context_is_reloaded(world: &mut Spec) {
    // the move is recorded on the session itself, which is what the next turn reads.
    let id = world.session.clone().expect("a session");
    let row = world
        .ensure_manager()
        .store()
        .get_session(&id)
        .expect("get")
        .expect("a session");
    assert!(row.cwd.ends_with("moved"), "{}", row.cwd);
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::CONTEXT_LOADED)
            .is_empty(),
        "the new directory's context was not recorded"
    );
}

pub(crate) fn a_deleted_session_included(world: &mut Spec) {
    let id = world.ensure_session();
    world.ensure_manager().delete_session(&id).expect("delete");
    world.rpc("session.list", json!({"include_deleted": true}));
}

pub(crate) fn the_deleted_session_replays(world: &mut Spec) {
    let listed = world.result();
    let id = world.session.clone().expect("a session");
    let row = listed
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == json!(id)))
        .cloned()
        .expect("the deleted session");
    assert_eq!(row["state"], json!("deleted"));
    assert!(!world.events().is_empty(), "its events were dropped");
}

pub(crate) fn delete_during_a_turn(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = Vec::new();
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    world.rpc("session.delete", json!({"session_id": id}));
}

pub(crate) fn the_delete_is_refused(world: &mut Spec) {
    assert_eq!(world.code(), -32004);
}

pub(crate) fn restore_a_deleted_session(world: &mut Spec) {
    let id = world.ensure_session();
    world.ensure_manager().delete_session(&id).expect("delete");
    world.rpc("session.restore", json!({"session_id": id}));
}

pub(crate) fn the_session_is_restored(world: &mut Spec) {
    let states = world.of_kind(sa_proto::session::kinds::SESSION_STATE);
    assert!(
        states.iter().any(|event| event["state"] == json!("active")),
        "{states:?}"
    );
}

pub(crate) fn restore_an_active_session(world: &mut Spec) {
    let id = world.ensure_session();
    world.rpc("session.restore", json!({"session_id": id}));
}

pub(crate) fn the_restore_appends_nothing(world: &mut Spec) {
    assert!(world
        .of_kind(sa_proto::session::kinds::SESSION_STATE)
        .is_empty());
}

pub(crate) fn fork(world: &mut Spec) {
    let id = world.ensure_session();
    world.rpc("session.fork", json!({"session_id": id}));
}

pub(crate) fn the_fork_is_not_implemented(world: &mut Spec) {
    assert_eq!(world.code(), -32014);
    assert!(!world.message().is_empty());
}

pub(crate) async fn a_session_with_usage(world: &mut Spec) {
    world.script = vec![crate::world::says("hi")];
    world.run_turn("go").await;
}

pub(crate) fn the_usage_is_reported(world: &mut Spec) {
    let id = world.session.clone().expect("a session");
    world.rpc("session.usage", json!({"session_id": id}));
    let result = world.result();
    assert!(result["prompt_tokens"].is_number(), "{result}");
    assert!(result["cached_tokens"].is_number(), "{result}");
}

pub(crate) async fn no_pricing(world: &mut Spec) {
    world.models = vec![crate::world::model_with("unpriced", None, &[])];
    world.script = vec![crate::world::says("hi")];
    world.run_turn("go").await;
    let id = world.session.clone().expect("a session");
    world.rpc("session.usage", json!({"session_id": id}));
}

pub(crate) fn the_cost_is_absent(world: &mut Spec) {
    let result = world.result();
    assert!(
        result.get("cost_micros").is_none(),
        "a price was invented: {result}"
    );
}

// ---- the scenarios, as tests ----

/// Creation records the owner and the directory
///
/// Requirement: Session creation
/// `session.create` SHALL create a session row, append `session.created` with the title, the
/// working directory, the client that asked, whether the title was chosen by the operator, the
/// owner `{host_fingerprint, epoch}` and the knowledge namespace set, then append `context.loaded`
/// describing what the directory provides, and notify every connection with `sessions.changed`. The
/// working directory SHALL be canonicalised. An explicit title SHALL never be overwritten; an
/// absent one SHALL default to the last component of the directory.
#[tokio::test(flavor = "multi_thread")]
async fn creation_records_the_owner_and_the_directory() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_session_is_created_for_a_directory(&mut world);
    crate::session_lifecycle::the_created_event_is_complete(&mut world);
}

/// An explicit title is preserved
///
/// Requirement: Session creation
/// `session.create` SHALL create a session row, append `session.created` with the title, the
/// working directory, the client that asked, whether the title was chosen by the operator, the
/// owner `{host_fingerprint, epoch}` and the knowledge namespace set, then append `context.loaded`
/// describing what the directory provides, and notify every connection with `sessions.changed`. The
/// working directory SHALL be canonicalised. An explicit title SHALL never be overwritten; an
/// absent one SHALL default to the last component of the directory.
#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_title_is_preserved() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_session_with_a_title(&mut world);
    crate::session_lifecycle::the_title_is_exact(&mut world);
}

/// Creation is announced to every window
///
/// Requirement: Session creation
/// `session.create` SHALL create a session row, append `session.created` with the title, the
/// working directory, the client that asked, whether the title was chosen by the operator, the
/// owner `{host_fingerprint, epoch}` and the knowledge namespace set, then append `context.loaded`
/// describing what the directory provides, and notify every connection with `sessions.changed`. The
/// working directory SHALL be canonicalised. An explicit title SHALL never be overwritten; an
/// absent one SHALL default to the last component of the directory.
#[tokio::test(flavor = "multi_thread")]
async fn creation_is_announced_to_every_window() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::two_clients_are_connected(&mut world);
    crate::session_lifecycle::both_receive_the_change(&mut world);
}

/// Only an active session takes a turn
///
/// Requirement: Session states
/// A session SHALL be in one of `active`, `quiescing`, `relocating`, `relocated`, `interrupted` or
/// `deleted`. Only `active` is writable, and `interrupted` SHALL be accepted by `turn.start`, which
/// moves it to `active` and records the transition.
#[tokio::test(flavor = "multi_thread")]
async fn only_an_active_session_takes_a_turn() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_turn_on_a_relocated_session(&mut world);
    crate::session_lifecycle::the_relocated_turn_is_refused(&mut world);
}

/// An interrupted session accepts a new turn
///
/// Requirement: Session states
/// A session SHALL be in one of `active`, `quiescing`, `relocating`, `relocated`, `interrupted` or
/// `deleted`. Only `active` is writable, and `interrupted` SHALL be accepted by `turn.start`, which
/// moves it to `active` and records the transition.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_session_accepts_a_new_turn() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_turn_on_an_interrupted_session(&mut world);
    crate::session_lifecycle::the_session_returns_to_active(&mut world);
}

/// A deleted session is hidden by default
///
/// Requirement: Session listing
/// `session.list` SHALL return each session's id, title, state, working directory, owner epoch,
/// model, effort, creation time and update time, most recently updated first. Deleted sessions
/// SHALL be omitted unless `include_deleted` is true. A session with no stored effort SHALL report
/// the effort a turn would actually use.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_session_is_hidden_by_default() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_deleted_session_is_listed(&mut world);
    crate::session_lifecycle::the_deleted_session_is_absent(&mut world);
}

/// Tabs can be ordered without shuffling
///
/// Requirement: Session listing
/// `session.list` SHALL return each session's id, title, state, working directory, owner epoch,
/// model, effort, creation time and update time, most recently updated first. Deleted sessions
/// SHALL be omitted unless `include_deleted` is true. A session with no stored effort SHALL report
/// the effort a turn would actually use.
#[tokio::test(flavor = "multi_thread")]
async fn tabs_can_be_ordered_without_shuffling() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::two_sessions_are_listed(&mut world);
    crate::session_lifecycle::each_carries_its_times(&mut world);
}

/// Two clients hold one session
///
/// Requirement: Attach is not ownership
/// `session.attach` SHALL return the session summary and a window of its events from `from_seq`,
/// and SHALL NOT tie the session to the connection. Any number of clients SHALL hold the same
/// session at once, and no client SHALL evict another.
#[tokio::test(flavor = "multi_thread")]
async fn two_clients_hold_one_session() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::two_clients_attach(&mut world);
    crate::session_lifecycle::both_get_the_history(&mut world);
}

/// A turn started by one client is visible to the other
///
/// Requirement: Attach is not ownership
/// `session.attach` SHALL return the session summary and a window of its events from `from_seq`,
/// and SHALL NOT tie the session to the connection. Any number of clients SHALL hold the same
/// session at once, and no client SHALL evict another.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_started_by_one_client_is_visible_to_the_other() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_turn_with_a_subscriber(&mut world).await;
    crate::session_lifecycle::the_second_receives_the_events(&mut world);
}

/// A rename is pushed to subscribers
///
/// Requirement: Rename and working directory
/// `session.rename` and `session.cwd` SHALL update the session, append `session.renamed` or
/// `session.cwd`, and push the event to subscribers. `session.cwd` SHALL refuse a path that is not
/// an existing directory, and SHALL record the new directory's context.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_is_pushed_to_subscribers() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_subscribed_rename(&mut world);
    crate::session_lifecycle::the_rename_is_recorded(&mut world);
}

/// A missing directory is refused
///
/// Requirement: Rename and working directory
/// `session.rename` and `session.cwd` SHALL update the session, append `session.renamed` or
/// `session.cwd`, and push the event to subscribers. `session.cwd` SHALL refuse a path that is not
/// an existing directory, and SHALL record the new directory's context.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_directory_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_missing_directory(&mut world);
    crate::session_lifecycle::the_move_is_refused(&mut world);
}

/// Moving a session records what applies there
///
/// Requirement: Rename and working directory
/// `session.rename` and `session.cwd` SHALL update the session, append `session.renamed` or
/// `session.cwd`, and push the event to subscribers. `session.cwd` SHALL refuse a path that is not
/// an existing directory, and SHALL record the new directory's context.
#[tokio::test(flavor = "multi_thread")]
async fn moving_a_session_records_what_applies_there() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_session_moves(&mut world);
    crate::session_lifecycle::the_context_is_reloaded(&mut world);
}

/// Deleting keeps the history
///
/// Requirement: Deletion is a tombstone
/// `session.delete` SHALL move the session to `deleted`, append `session.state` with the reason,
/// and retain the event log. It SHALL be refused with `-32004` while a turn is in flight. There
/// SHALL be no purge.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_keeps_the_history() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_deleted_session_included(&mut world);
    crate::session_lifecycle::the_deleted_session_replays(&mut world);
}

/// A busy session is not deleted
///
/// Requirement: Deletion is a tombstone
/// `session.delete` SHALL move the session to `deleted`, append `session.state` with the reason,
/// and retain the event log. It SHALL be refused with `-32004` while a turn is in flight. There
/// SHALL be no purge.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_session_is_not_deleted() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::delete_during_a_turn(&mut world);
    crate::session_lifecycle::the_delete_is_refused(&mut world);
}

/// A deleted session is brought back
///
/// Requirement: Restore
/// `session.restore` SHALL bring a deleted session back to `active`, appending `session.state` with
/// the reason and announcing the change. Restoring a session that is not deleted SHALL succeed
/// without appending anything.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_session_is_brought_back() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::restore_a_deleted_session(&mut world);
    crate::session_lifecycle::the_session_is_restored(&mut world);
}

/// Restoring a live session is not an error
///
/// Requirement: Restore
/// `session.restore` SHALL bring a deleted session back to `active`, appending `session.state` with
/// the reason and announcing the change. Restoring a session that is not deleted SHALL succeed
/// without appending anything.
#[tokio::test(flavor = "multi_thread")]
async fn restoring_a_live_session_is_not_an_error() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::restore_an_active_session(&mut world);
    crate::session_lifecycle::the_restore_appends_nothing(&mut world);
}

/// Fork is refused as not yet
///
/// Requirement: Fork is not yet implemented
/// `session.fork` SHALL answer `-32014` with a message naming the milestone, so a client can
/// distinguish an unbuilt method from an unknown one.
#[tokio::test(flavor = "multi_thread")]
async fn fork_is_refused_as_not_yet() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::fork(&mut world);
    crate::session_lifecycle::the_fork_is_not_implemented(&mut world);
}

/// Usage sums the turn's reported figures
///
/// Requirement: Usage accounting
/// `session.usage` SHALL sum the prompt, completion and cached token counts of every
/// `llm.completed` event in the session. `cost_micros` SHALL be absent when the endpoint prices
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn usage_sums_the_turn_s_reported_figures() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::a_session_with_usage(&mut world).await;
    crate::session_lifecycle::the_usage_is_reported(&mut world);
}

/// An unpriced endpoint claims no cost
///
/// Requirement: Usage accounting
/// `session.usage` SHALL sum the prompt, completion and cached token counts of every
/// `llm.completed` event in the session. `cost_micros` SHALL be absent when the endpoint prices
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn an_unpriced_endpoint_claims_no_cost() {
    let mut world = crate::world::Spec::default();
    crate::session_lifecycle::no_pricing(&mut world).await;
    crate::session_lifecycle::the_cost_is_absent(&mut world);
}
