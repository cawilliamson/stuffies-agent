//! an interrupted session must be resumable.
#![expect(clippy::expect_used, reason = "tests assert by panicking")]

use std::sync::Arc;

use sa_core::llm::Provider;
use sa_core::manager::{Manager, ManagerConfig, NewTurn};
use sa_core::store::Store;
use sa_core::test_model::{done, text, ScriptEvent, ScriptedProvider};
use sa_proto::session::SessionState;

fn manager(dir: &std::path::Path, script: Vec<Vec<ScriptEvent>>) -> Arc<Manager> {
    let store = Store::open(&dir.join("sa.db")).expect("store");
    let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(script));
    Arc::new(Manager::new(
        store,
        Arc::new(
            ManagerConfig::new("test-host".to_owned(), provider)
                .with_max_tokens(None)
                .with_lock_dir(dir.join("locks"))
                .with_checkpoint_dir(dir.join("checkpoints"))
                .with_spill_dir(dir.join("spill"))
                .with_projects_dir(
                    dir.parent()
                        .and_then(std::path::Path::parent)
                        .map_or_else(|| dir.to_path_buf(), std::path::Path::to_path_buf),
                )
                .with_context_dir(dir.join("context"))
                .with_turn_timeout_secs(30)
                .with_tool_timeout_secs(600)
                .with_aux_budget_secs(5)
                .with_models(Arc::new(std::sync::Mutex::new(Vec::new())))
                .with_mcp(Arc::new(sa_core::mcp::Hub::empty()))
                .with_lsp(Arc::new(sa_core::lsp::Hub::new())),
        ),
    ))
}

fn script() -> Vec<Vec<ScriptEvent>> {
    vec![
        vec![
            text("carrying on".to_owned()),
            done("stop".to_owned(), 1, 1, 0),
        ],
        vec![text("second".to_owned()), done("stop".to_owned(), 1, 1, 0)],
    ]
}

#[tokio::test]
async fn an_interrupted_session_can_take_a_new_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), script());
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    // simulate what recovery does after a daemon restart mid-turn.
    manager
        .store()
        .set_session_state(&session, SessionState::Interrupted)
        .expect("interrupt");

    let started = manager.start_turn(&NewTurn::new(&session, "keep going").detached());
    assert!(
        started.is_ok(),
        "an interrupted session must accept a turn: {:?}",
        started.err()
    );

    // and it must be back to a writable state.
    let row = manager
        .store()
        .get_session(&session)
        .expect("get")
        .expect("session");
    assert_eq!(row.state, SessionState::Active);
}

#[tokio::test]
async fn a_relocated_session_still_refuses_a_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), script());
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    manager
        .store()
        .set_session_state(&session, SessionState::Relocated)
        .expect("relocate");

    let started = manager.start_turn(&NewTurn::new(&session, "nope").detached());
    assert!(started.is_err(), "a relocated session is read-only");
}

#[tokio::test]
async fn attached_images_do_not_inflate_the_context_estimate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), script());
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    let before = manager.estimate_tokens(&session);
    // a picture big enough to dwarf the prompt in the log.
    let image = sa_proto::session::ImageAttachment::new(
        "image/png",
        "A".repeat(400_000),
        Some("shot.png".to_owned()),
    );
    manager
        .start_turn(
            &NewTurn::new(&session, "look")
                .detached()
                .with_images(&[image]),
        )
        .expect("start");

    let after = manager.estimate_tokens(&session);
    assert!(
        after > before,
        "the picture is part of the view now that history replays it: {before} -> {after}"
    );
    assert!(
        after < before + 5_000,
        "400k of base64 must count as one attachment, not 100k tokens: {before} -> {after}"
    );
}
