//! the whole local project -> handover -> remote goal -> handback route.

use std::sync::Arc;
use std::time::Duration;

use sa_core::dispatcher::{ConnState, Dispatcher};
use sa_core::keys::{KeyEntry, KeyKind, KeyStore};
use sa_core::llm::Provider;
use sa_core::manager::{Manager, ManagerConfig, NewTurn, RemoteEndpoint};
use sa_core::store::Store;
use sa_core::test_model::{done, text, ScriptedProvider};
use sa_proto::rpc::{Id, Request};
use sa_transport::Identity;
use serde_json::{json, Value};
use tokio::sync::mpsc;

fn manager_config(root: &std::path::Path, provider: Arc<dyn Provider>) -> ManagerConfig {
    ManagerConfig::new("test-host".to_owned(), provider)
        .with_max_tokens(None)
        .with_lock_dir(root.join("run/locks"))
        .with_checkpoint_dir(root.join("state/checkpoints"))
        .with_spill_dir(root.join("state/spill"))
        .with_projects_dir(root.join("projects"))
        .with_context_dir(root.join("context"))
        .with_handover_dir(root.join("state/handover"))
        .with_transfer_dir(root.join("state/transfers"))
        .with_identity_path(root.join("identity.key"))
        .with_turn_timeout_secs(30)
        .with_tool_timeout_secs(600)
        .with_aux_budget_secs(5)
}

fn call(
    dispatcher: &Dispatcher,
    conn: &mut ConnState,
    id: i64,
    method: &str,
    params: Value,
) -> Value {
    let request = Request::new(Id::Number(id), method, Some(params));
    let response = dispatcher.handle(conn, request).expect("response");
    serde_json::to_value(response).expect("frame")
}

async fn wait_notification(notes: &mut mpsc::Receiver<Value>, method: &str, job: &str) -> Value {
    let deadline = Duration::from_secs(30);
    let result = tokio::time::timeout(deadline, async {
        loop {
            let Some(frame) = notes.recv().await else {
                panic!("notification channel closed");
            };
            if frame.get("method").and_then(Value::as_str) == Some(method)
                && frame.pointer("/params/job_id").and_then(Value::as_str) == Some(job)
            {
                return frame;
            }
        }
    })
    .await;
    result.unwrap_or_else(|_| panic!("timed out waiting for {method} ({job})"))
}

async fn wait_idle(manager: &Arc<Manager>, session_id: &str) {
    let deadline = Duration::from_secs(10);
    tokio::time::timeout(deadline, async {
        loop {
            if manager.turn_status(session_id).state != "running" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("session {session_id} never went idle"));
}

async fn wait_prompt(manager: &Arc<Manager>, session_id: &str, needle: &str) {
    let deadline = Duration::from_secs(10);
    tokio::time::timeout(deadline, async {
        loop {
            let seen = manager
                .store()
                .events_since(session_id, 0, 10_000)
                .expect("events")
                .0
                .iter()
                .any(|event| {
                    event.kind == sa_proto::session::kinds::TURN_STARTED
                        && event
                            .payload
                            .get("prompt")
                            .and_then(Value::as_str)
                            .is_some_and(|prompt| prompt.contains(needle))
                });
            if seen {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no prompt containing {needle:?}"));
}

fn ssh_key(dir: &std::path::Path) -> String {
    let path = dir.join(format!("id-{}", uuid::Uuid::new_v4()));
    let status = std::process::Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&path)
        .status()
        .expect("ssh-keygen");
    assert!(status.success(), "ssh-keygen failed");
    std::fs::read_to_string(&path).expect("ssh private key")
}

/// Local work, handover to the remote daemon, a goal loop that keeps working remotely, a
/// selected project key synced to the remote, then handback with the remote changes.
#[tokio::test(flavor = "multi_thread")]
async fn the_local_to_remote_goal_to_handback_route_works_end_to_end() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let local_root = root.join("local");
    let remote_root = root.join("remote");
    std::fs::create_dir_all(&local_root).expect("local root");
    std::fs::create_dir_all(&remote_root).expect("remote root");

    // the remote listener admits the local daemon's device identity.
    let local_identity_path = local_root.join("identity.key");
    let local_identity = Identity::load_or_create(&local_identity_path).expect("identity");
    let allowlist = remote_root.join("authorized_devices");
    std::fs::write(&allowlist, local_identity.public_hex()).expect("allowlist");
    let listener = Arc::new(
        stuffies_agent_daemon::tcp::bind(
            "127.0.0.1:0".parse().expect("loopback"),
            &remote_root.join("identity.key"),
            &allowlist,
        )
        .expect("bind listener"),
    );
    let addr = listener.local_addr().expect("address");

    let remote_provider = Arc::new(ScriptedProvider::new(vec![
        vec![text("working remotely"), done("stop", 1, 1, 0)],
        vec![text("still working remotely"), done("stop", 1, 1, 0)],
    ]));
    let remote_keys = Arc::new(
        KeyStore::open(remote_root.join("keys.json"), remote_root.join("run/keys"))
            .expect("remote keys"),
    );
    let remote_manager = Arc::new(Manager::new(
        Store::open(&remote_root.join("state/sa.db")).expect("store"),
        Arc::new(
            manager_config(
                &remote_root,
                Arc::clone(&remote_provider) as Arc<dyn Provider>,
            )
            .with_handover_target()
            .with_keys(Arc::clone(&remote_keys)),
        ),
    ));
    let remote_dispatcher = Arc::new(Dispatcher::new(Arc::clone(&remote_manager)));
    let accepting = Arc::clone(&listener);
    let serving = Arc::clone(&remote_manager);
    tokio::spawn(async move {
        while accepting
            .accept(Arc::clone(&remote_dispatcher), Arc::clone(&serving))
            .await
            .is_ok()
        {}
    });

    let local_provider = Arc::new(ScriptedProvider::new(vec![vec![
        text("local edit"),
        done("stop", 1, 1, 0),
    ]]));
    let local_keys = Arc::new(
        KeyStore::open(local_root.join("keys.json"), local_root.join("run/keys"))
            .expect("local keys"),
    );
    let local_manager = Arc::new(Manager::new(
        Store::open(&local_root.join("state/sa.db")).expect("store"),
        Arc::new(
            manager_config(
                &local_root,
                Arc::clone(&local_provider) as Arc<dyn Provider>,
            )
            .with_remote(Some(RemoteEndpoint::new(
                addr.to_string(),
                listener.public_hex(),
            )))
            .with_keys(Arc::clone(&local_keys)),
        ),
    ));
    let local_dispatcher = Dispatcher::new(Arc::clone(&local_manager));
    let (conn_id, mut notes) = local_manager.register_connection().expect("connection");
    let mut conn = ConnState::new(conn_id);
    let hello = call(
        &local_dispatcher,
        &mut conn,
        1,
        "hello",
        json!({"protocol": 1, "client": "spec", "client_version": "0"}),
    );
    assert!(hello["error"].is_null(), "{hello}");

    // /project and local work.
    let added = call(
        &local_dispatcher,
        &mut conn,
        2,
        "project.add",
        json!({"group": "work", "name": "demo"}),
    );
    assert!(added["error"].is_null(), "{added}");
    let local_project = added["result"]["path"]
        .as_str()
        .expect("project path")
        .to_owned();
    std::fs::write(
        std::path::Path::new(&local_project).join("work.txt"),
        "local\n",
    )
    .expect("write local file");
    let local_session = call(
        &local_dispatcher,
        &mut conn,
        3,
        "session.create",
        json!({"cwd": local_project}),
    )["result"]["session_id"]
        .as_str()
        .expect("session id")
        .to_owned();
    let started = call(
        &local_dispatcher,
        &mut conn,
        4,
        "turn.start",
        json!({"session_id": local_session, "prompt": "do local work"}),
    );
    assert!(started["error"].is_null(), "{started}");
    wait_idle(&local_manager, &local_session).await;

    // a key added globally and selected for this project.
    let mut entry = KeyEntry::default();
    entry.name = "demo-ssh".to_owned();
    entry.kind = KeyKind::Ssh;
    entry.private_key = ssh_key(local_root.as_path());
    local_manager.key_add(entry).expect("key add");
    local_manager
        .key_select("project:work/demo", vec!["demo-ssh".to_owned()])
        .expect("key select");

    // /handover: the project and the key selection reach the remote.
    let handover = call(
        &local_dispatcher,
        &mut conn,
        5,
        "project.handover",
        json!({"group": "work", "name": "demo"}),
    );
    assert!(handover["error"].is_null(), "{handover}");
    let job = handover["result"]["job_id"]
        .as_str()
        .expect("job id")
        .to_owned();
    let finished = wait_notification(&mut notes, "project.handover.done", &job).await;
    assert_eq!(finished["params"]["direction"], json!("over"));
    assert_eq!(
        local_manager.project_lock_reason("work", "demo").as_deref(),
        Some("handed over to remote")
    );
    let remote_project = remote_root.join("projects/work/demo");
    assert_eq!(
        std::fs::read_to_string(remote_project.join("work.txt")).expect("remote file"),
        "local\n"
    );

    // the local daemon's key snapshot is synced to the remote and applies to the project.
    let snapshot = local_manager.key_export().expect("export");
    drop(remote_manager.key_sync(snapshot).expect("key sync"));
    let env: std::collections::HashMap<String, String> = remote_manager
        .key_env_for(&remote_project)
        .into_iter()
        .collect();
    assert!(
        env.get("GIT_SSH_COMMAND")
            .is_some_and(|command| command.contains("ssh-demo-ssh")),
        "{env:?}"
    );

    // /goal on the remote tab: the first turn ends without goal_done and the loop nudges.
    let remote_session = remote_manager
        .create_session(
            remote_project.to_str().expect("utf8"),
            None,
            "remote-client",
        )
        .expect("remote session")
        .session_id;
    remote_manager
        .set_goal(&remote_session, "finish the long task", 4)
        .expect("goal set");
    remote_manager
        .start_turn(&NewTurn::new(&remote_session, "finish the long task").detached())
        .expect("remote turn");
    wait_prompt(&remote_manager, &remote_session, "Keep working on the goal").await;
    let status = remote_manager.goal_status(&remote_session).expect("status");
    assert!(status.active, "{status:?}");
    assert!(status.iterations >= 1, "{status:?}");
    remote_manager
        .stop_goal(&remote_session, "user")
        .expect("goal stop");
    wait_idle(&remote_manager, &remote_session).await;

    // remote work changed the project while it was handed over.
    std::fs::write(remote_project.join("work.txt"), "changed remotely\n").expect("remote change");
    std::fs::write(remote_project.join("remote-only.txt"), "new on remote\n").expect("remote add");

    // /handback in the morning brings the remote changes back and removes the remote copy.
    let handback = call(
        &local_dispatcher,
        &mut conn,
        6,
        "project.handback",
        json!({"group": "work", "name": "demo"}),
    );
    assert!(handback["error"].is_null(), "{handback}");
    let job = handback["result"]["job_id"]
        .as_str()
        .expect("job id")
        .to_owned();
    let finished = wait_notification(&mut notes, "project.handover.done", &job).await;
    assert_eq!(finished["params"]["direction"], json!("back"));
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(&local_project).join("work.txt"))
            .expect("local file"),
        "changed remotely\n"
    );
    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(&local_project).join("remote-only.txt"))
            .expect("remote add returned"),
        "new on remote\n"
    );
    assert!(
        !remote_project.exists(),
        "the handed-back project is removed from remote"
    );
    assert_eq!(local_manager.project_lock_reason("work", "demo"), None);
    // the local project is usable again.
    local_manager
        .create_session(&local_project, None, "test")
        .expect("local session after handback");
}
