//! the terminal the daemon runs on its own host: a shell behind a pty, driven from a client.

use base64::Engine as _;
use serde_json::json;

use crate::world::Spec;

fn encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode(text: &str) -> String {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text)
        .unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// opens a terminal in the workspace and keeps the id it was given.
pub(crate) async fn a_terminal_is_opened(world: &mut Spec) {
    let cwd = world.ensure_dir().to_string_lossy().into_owned();
    let client = world.ensure_client();
    client.handshake("spec").await.expect("the handshake");
    let opened = client
        .call("term.open", json!({"cwd": cwd, "cols": 80, "rows": 24}))
        .await
        .expect("term.open");
    world.rendered = Some(opened["term_id"].as_str().unwrap_or_default().to_owned());
}

pub(crate) fn the_terminal_has_an_id(world: &mut Spec) {
    let id = world.rendered.clone().unwrap_or_default();
    assert!(!id.is_empty(), "term.open returned no terminal id");
}

/// types a command into the terminal and collects what comes back.
pub(crate) async fn a_command_is_typed(world: &mut Spec) {
    let id = world.rendered.clone().unwrap_or_default();
    let client = world.client.as_mut().expect("a client");
    client
        .call(
            "term.input",
            json!({"term_id": id, "data": encode(b"echo from-the-daemon\r")}),
        )
        .await
        .expect("term.input");

    let deadline = tokio::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(10))
        .expect("deadline");
    let mut seen = String::new();
    while seen.matches("from-the-daemon").count() < 2 {
        let frame = tokio::time::timeout_at(deadline, client.next_notification())
            .await
            .expect("the terminal answered")
            .expect("a frame");
        if frame["method"] == "term.output" && frame["params"]["term_id"] == json!(id) {
            seen.push_str(&decode(
                frame["params"]["data"].as_str().unwrap_or_default(),
            ));
        }
    }
    world.rendered = Some(seen);
}

pub(crate) fn the_command_ran_on_the_daemon(world: &mut Spec) {
    let seen = world.rendered.clone().unwrap_or_default();
    // the command is echoed by the terminal and its output printed: the second line is the
    // shell's own answer, not the client's echo.
    assert!(
        seen.matches("from-the-daemon").count() >= 2,
        "the shell did not run the command: {seen:?}"
    );
}

/// closes the terminal the scenario opened.
pub(crate) async fn a_terminal_is_closed(world: &mut Spec) {
    let id = world.rendered.clone().unwrap_or_default();
    let client = world.client.as_mut().expect("a client");
    client
        .call("term.close", json!({"term_id": id}))
        .await
        .expect("term.close");
}

pub(crate) async fn the_shell_has_ended(world: &mut Spec) {
    let id = world.rendered.clone().unwrap_or_default();
    let client = world.client.as_mut().expect("a client");
    let deadline = tokio::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(10))
        .expect("deadline");
    loop {
        let frame = tokio::time::timeout_at(deadline, client.next_notification())
            .await
            .expect("the shell ended")
            .expect("a frame");
        if frame["method"] == "term.exited" && frame["params"]["term_id"] == json!(id) {
            break;
        }
    }
    // and the id is forgotten: a client cannot type into a terminal that is gone.
    let error = client
        .call(
            "term.input",
            json!({"term_id": id, "data": encode(b"true\r")}),
        )
        .await
        .expect_err("a closed terminal takes no input");
    assert!(
        error.to_string().contains("no terminal with that id"),
        "not the unknown-terminal refusal: {error}"
    );
}

/// a resize on a terminal that does not exist is refused with the params error.
pub(crate) async fn an_unknown_terminal_is_resized(world: &mut Spec) {
    let client = world.ensure_client();
    client.handshake("spec").await.expect("the handshake");
    world.rendered = Some(
        match client
            .call(
                "term.resize",
                json!({"term_id": "term-nope", "cols": 40, "rows": 10}),
            )
            .await
        {
            Ok(value) => format!("accepted: {value}"),
            Err(err) => err.to_string(),
        },
    );
}

pub(crate) fn the_resize_is_refused(world: &mut Spec) {
    let error = world.rendered.clone().unwrap_or_default();
    assert!(
        error.contains("no terminal with that id") && error.contains("-32602"),
        "not the unknown-terminal refusal: {error}"
    );
}

// ---- the scenarios, as tests ----

/// A terminal runs a command on the daemon's host
///
/// Requirement: Daemon-side terminal
/// `/term` SHALL open a shell behind a pty on the host the daemon runs on. The daemon SHALL own
/// the pty and the process; the client SHALL receive the raw output stream and render it itself.
/// `term.open` SHALL answer with a terminal id, `term.input` SHALL send keystrokes to the shell,
/// `term.resize` SHALL tell the pty its size and `term.close` SHALL stop the shell. Output SHALL be
/// pushed to the connection that opened the terminal as `term.output` and its end announced as
/// `term.exited`.
#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_runs_a_command_on_the_daemon_s_host() {
    let mut world = crate::world::Spec::default();
    crate::terminal::a_terminal_is_opened(&mut world).await;
    crate::terminal::the_terminal_has_an_id(&mut world);
    crate::terminal::a_command_is_typed(&mut world).await;
    crate::terminal::the_command_ran_on_the_daemon(&mut world);
}

/// Closing a terminal stops its shell
///
/// Requirement: Daemon-side terminal
/// `/term` SHALL open a shell behind a pty on the host the daemon runs on. The daemon SHALL own
/// the pty and the process; the client SHALL receive the raw output stream and render it itself.
/// `term.open` SHALL answer with a terminal id, `term.input` SHALL send keystrokes to the shell,
/// `term.resize` SHALL tell the pty its size and `term.close` SHALL stop the shell. Output SHALL be
/// pushed to the connection that opened the terminal as `term.output` and its end announced as
/// `term.exited`.
#[tokio::test(flavor = "multi_thread")]
async fn closing_a_terminal_stops_its_shell() {
    let mut world = crate::world::Spec::default();
    crate::terminal::a_terminal_is_opened(&mut world).await;
    crate::terminal::a_terminal_is_closed(&mut world).await;
    crate::terminal::the_shell_has_ended(&mut world).await;
}

/// A terminal request names a live terminal
///
/// Requirement: Daemon-side terminal
/// `/term` SHALL open a shell behind a pty on the host the daemon runs on. The daemon SHALL own
/// the pty and the process; the client SHALL receive the raw output stream and render it itself.
/// `term.open` SHALL answer with a terminal id, `term.input` SHALL send keystrokes to the shell,
/// `term.resize` SHALL tell the pty its size and `term.close` SHALL stop the shell. Output SHALL be
/// pushed to the connection that opened the terminal as `term.output` and its end announced as
/// `term.exited`.
#[tokio::test(flavor = "multi_thread")]
async fn a_terminal_request_names_a_live_terminal() {
    let mut world = crate::world::Spec::default();
    crate::terminal::an_unknown_terminal_is_resized(&mut world).await;
    crate::terminal::the_resize_is_refused(&mut world);
}
