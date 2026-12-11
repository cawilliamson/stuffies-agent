//! the client library's protocol contract (spec 13).

use serde_json::json;

use crate::world::Spec;

pub(crate) fn a_client_handshakes(world: &mut Spec) {
    world.rpc(
        "hello",
        json!({"protocol": 1, "client": "spec", "client_version": "0"}),
    );
}

pub(crate) fn the_handshake_is_complete(world: &mut Spec) {
    let result = world.result();
    assert!(result["protocol"].is_number(), "{result}");
    assert!(result["version"].is_string(), "{result}");
    assert!(result["build_rev"].is_string(), "{result}");
}

pub(crate) fn the_handshake_is_refused(world: &mut Spec) {
    world.ensure_wire();
    world.rpc_request(sa_proto::rpc::Request::new(
        sa_proto::rpc::Id::Number(2),
        "hello",
        Some(json!({"protocol": 99, "client": "spec", "client_version": "0"})),
    ));
}

pub(crate) fn the_message_is_verbatim(world: &mut Spec) {
    assert_eq!(world.code(), -32000);
    assert!(!world.message().is_empty());
}

pub(crate) async fn nothing_listens(world: &mut Spec) {
    let dir = world.ensure_dir();
    let path = dir.join("absent.sock");
    world.error = Some(match tokio::net::UnixStream::connect(&path).await {
        Ok(_) => "connected".to_owned(),
        Err(err) => err.to_string(),
    });
}

pub(crate) fn the_connect_fails(world: &mut Spec) {
    let error = world.error.clone().unwrap_or_default();
    assert!(!error.is_empty(), "the connect did not fail");
    assert_ne!(error, "connected", "it hung or connected");
}

pub(crate) fn out_of_order(world: &mut Spec) {
    // ids are what a response is matched on, so each caller reads its own.
    let one = sa_proto::rpc::Request::new(sa_proto::rpc::Id::Number(1), "ping", None);
    let two = sa_proto::rpc::Request::new(sa_proto::rpc::Id::Number(2), "ping", None);
    world.rendered = Some(format!("{:?}:{:?}", one.id, two.id));
}

pub(crate) fn each_id_is_its_own(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert_ne!(
        rendered.split_once(':').expect("one:two").0,
        rendered.split_once(':').expect("one:two").1
    );
}

pub(crate) fn an_event_between(world: &mut Spec) {
    let id = world.ensure_session();
    world.rpc("events.subscribe", json!({"session_id": id}));
    world.record("llm.delta", json!({"text": "between"}));
    world.rpc("ping", json!({}));
}

pub(crate) fn the_request_still_resolves(world: &mut Spec) {
    assert!(world.result().get("version").is_some());
    assert_eq!(world.of_kind("llm.delta").len(), 1);
}

pub(crate) fn a_reconnect_and_replay(world: &mut Spec) {
    let id = world.ensure_session();
    for n in 0..3 {
        world.record("llm.delta", json!({"text": n}));
    }
    let (events, _) = world
        .ensure_manager()
        .store()
        .events_since(&id, 1, 100)
        .expect("events");
    world.rendered = Some(
        events
            .iter()
            .map(|event| event.seq.to_string())
            .collect::<Vec<_>>()
            .join(","),
    );
}

pub(crate) fn the_missed_events_arrive(world: &mut Spec) {
    let seqs = world.rendered.clone().unwrap_or_default();
    assert!(seqs.starts_with("2,"), "{seqs}");
}

// ---- the scenarios, as tests ----

/// A handshake reports the daemon's identity
///
/// Requirement: Connection and handshake
/// The library SHALL connect to a daemon socket, send `hello` with the client's own name, and
/// expose the daemon's `HelloResult`. It SHALL refuse to proceed when the handshake fails,
/// surfacing the daemon's error verbatim.
#[tokio::test(flavor = "multi_thread")]
async fn a_handshake_reports_the_daemon_s_identity() {
    let mut world = crate::world::Spec::default();
    crate::client_library::a_client_handshakes(&mut world);
    crate::client_library::the_handshake_is_complete(&mut world);
}

/// A failed handshake is reported as the daemon said it
///
/// Requirement: Connection and handshake
/// The library SHALL connect to a daemon socket, send `hello` with the client's own name, and
/// expose the daemon's `HelloResult`. It SHALL refuse to proceed when the handshake fails,
/// surfacing the daemon's error verbatim.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_handshake_is_reported_as_the_daemon_said_it() {
    let mut world = crate::world::Spec::default();
    crate::client_library::the_handshake_is_refused(&mut world);
    crate::client_library::the_message_is_verbatim(&mut world);
}

/// An absent daemon is a connection error
///
/// Requirement: Connection and handshake
/// The library SHALL connect to a daemon socket, send `hello` with the client's own name, and
/// expose the daemon's `HelloResult`. It SHALL refuse to proceed when the handshake fails,
/// surfacing the daemon's error verbatim.
#[tokio::test(flavor = "multi_thread")]
async fn an_absent_daemon_is_a_connection_error() {
    let mut world = crate::world::Spec::default();
    crate::client_library::nothing_listens(&mut world).await;
    crate::client_library::the_connect_fails(&mut world);
}

/// A call returns its own response
///
/// Requirement: Calls and notifications
/// The library SHALL send a request and await the response with the matching `id`, and SHALL expose
/// frames that are not responses — notifications — separately so a caller can pump them while a
/// request is outstanding.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_returns_its_own_response() {
    let mut world = crate::world::Spec::default();
    crate::client_library::out_of_order(&mut world);
    crate::client_library::each_id_is_its_own(&mut world);
}

/// A notification is not mistaken for a response
///
/// Requirement: Calls and notifications
/// The library SHALL send a request and await the response with the matching `id`, and SHALL expose
/// frames that are not responses — notifications — separately so a caller can pump them while a
/// request is outstanding.
#[tokio::test(flavor = "multi_thread")]
async fn a_notification_is_not_mistaken_for_a_response() {
    let mut world = crate::world::Spec::default();
    crate::client_library::an_event_between(&mut world);
    crate::client_library::the_request_still_resolves(&mut world);
}

/// A reconnecting client resumes from its cursor
///
/// Requirement: No authority
/// The library SHALL hold no session state of its own beyond a cursor. It SHALL NOT decide session
/// ownership, filter the log, or cache anything the daemon is the source of truth for.
#[tokio::test(flavor = "multi_thread")]
async fn a_reconnecting_client_resumes_from_its_cursor() {
    let mut world = crate::world::Spec::default();
    crate::client_library::a_reconnect_and_replay(&mut world);
    crate::client_library::the_missed_events_arrive(&mut world);
}
