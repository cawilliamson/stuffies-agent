//! the client library's protocol contract, exercised through the library itself.

use serde_json::json;

use crate::world::Spec;

pub(crate) async fn a_client_handshakes(world: &mut Spec) {
    let client = world.ensure_client();
    world.rendered = Some(match client.handshake("spec").await {
        Ok(hello) => format!("{}|{}", hello.protocol, hello.version),
        Err(err) => format!("error: {err}"),
    });
}

pub(crate) fn the_handshake_is_complete(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    let (protocol, version) = rendered.split_once('|').expect("protocol|version");
    assert_eq!(protocol, "1", "{rendered}");
    assert!(
        !version.is_empty(),
        "the version was not exposed: {rendered}"
    );
}

pub(crate) async fn the_handshake_is_refused(world: &mut Spec) {
    let client = world.ensure_client();
    // a version the daemon does not speak: the library must hand the refusal back as the
    // daemon gave it rather than pretending the handshake worked.
    world.error = Some(
        match client
            .call(
                "hello",
                json!({"protocol": 99, "client": "spec", "client_version": "0"}),
            )
            .await
        {
            Ok(value) => format!("accepted: {value}"),
            Err(err) => err.to_string(),
        },
    );
}

pub(crate) fn the_message_is_verbatim(world: &mut Spec) {
    let error = world.error.clone().unwrap_or_default();
    assert!(
        error.contains("-32000") || error.contains("version mismatch"),
        "not the daemon's refusal: {error}"
    );
    assert!(
        error.contains("99"),
        "the version the client asked for is not named: {error}"
    );
}

pub(crate) async fn nothing_listens(world: &mut Spec) {
    let path = world.ensure_dir().join("absent.sock");
    world.error = Some(match sa_client::Client::connect(&path).await {
        Ok(_) => "connected".to_owned(),
        Err(err) => err.to_string(),
    });
}

pub(crate) fn the_connect_fails(world: &mut Spec) {
    let error = world.error.clone().unwrap_or_default();
    assert!(
        !error.is_empty() && error != "connected",
        "the connect did not fail: {error}"
    );
}

pub(crate) async fn an_event_between(world: &mut Spec) {
    let id = world.ensure_session();
    let manager = world.ensure_manager();
    let outcome = {
        let client = world.ensure_client();
        client
            .handshake("spec")
            .await
            .expect("the handshake must complete");
        client
            .call("events.subscribe", json!({"session_id": id}))
            .await
            .expect("subscribe");
        // the daemon pushes this to the connection while the next call is in flight.
        manager
            .append(&id, "llm.delta", &json!({"text": "between"}))
            .expect("append");
        client.call("ping", json!({})).await
    };
    world.rendered = Some(match outcome {
        Ok(value) => value["version"].as_str().unwrap_or_default().to_owned(),
        Err(err) => format!("error: {err}"),
    });
}

pub(crate) fn the_request_still_resolves(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert!(
        !rendered.is_empty() && !rendered.starts_with("error"),
        "the call did not resolve past the notification: {rendered}"
    );
}

pub(crate) async fn the_notification_is_kept(world: &mut Spec) {
    let outcome = match world
        .client
        .as_mut()
        .expect("a client")
        .next_notification()
        .await
    {
        Ok(frame) => format!("{}:{}", frame["method"], frame["params"]["kind"]),
        Err(err) => format!("error: {err}"),
    };
    world.rendered = Some(outcome);
}

pub(crate) fn the_notification_is_the_event(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    assert_eq!(
        rendered, "\"event\":\"llm.delta\"",
        "the notification was lost or misread: {rendered}"
    );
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
    crate::client_library::a_client_handshakes(&mut world).await;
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
    crate::client_library::the_handshake_is_refused(&mut world).await;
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

/// A notification is not mistaken for a response
///
/// Requirement: Calls and notifications
/// The library SHALL send a request and await the response with the matching `id`, and SHALL expose
/// frames that are not responses — notifications — separately so a caller can pump them while a
/// request is outstanding.
#[tokio::test(flavor = "multi_thread")]
async fn a_notification_is_not_mistaken_for_a_response() {
    let mut world = crate::world::Spec::default();
    crate::client_library::an_event_between(&mut world).await;
    crate::client_library::the_request_still_resolves(&mut world);
    crate::client_library::the_notification_is_kept(&mut world).await;
    crate::client_library::the_notification_is_the_event(&mut world);
}
