//! two sessions in one repository run at the same time.
//!
//! the workspace lock exists to keep two writers out of one working tree. held for a whole
//! turn it serialised the model calls too, so a window with several tabs had exactly one
//! tab doing anything at all.
#![expect(clippy::expect_used, reason = "tests assert by panicking")]

use std::sync::Arc;
use std::time::Duration;

use sa_core::agent::ToolExecutor as _;
use sa_core::llm::{LlmError, Provider, ToolCall};
use sa_core::manager::{Manager, ManagerConfig, NewTurn};
use sa_core::rig_core::driver::DynModel;
use sa_core::rig_core::operation::Completion;
use sa_core::store::Store;
use sa_core::test_model::{done, model_from_receiver};
use sa_core::tools::{GatedTools, ToolRegistry};
use sa_core::workspace::Gate;
use sa_proto::session::kinds;
use serde_json::json;
use tokio::sync::{mpsc, Barrier};

/// a provider whose streams only answer once `parties` of them are in flight at once, so a
/// daemon that serialises its sessions never finishes rather than merely running slowly.
struct BarrierProvider {
    barrier: Arc<Barrier>,
}

impl Provider for BarrierProvider {
    fn model(&self, model: &str) -> Result<DynModel<Completion>, LlmError> {
        let barrier = Arc::clone(&self.barrier);
        let (tx, rx) = mpsc::channel(8);
        tokio::spawn(async move {
            barrier.wait().await;
            tx.send(done("stop", 1, 1, 0)).await.unwrap_or(());
        });
        Ok(model_from_receiver(model, rx))
    }
}

fn manager(root: &std::path::Path, provider: Arc<dyn Provider>) -> Arc<Manager> {
    let store = Store::open(&root.join("sa.db")).expect("store");
    Arc::new(Manager::new(
        store,
        Arc::new(
            ManagerConfig::new("test-host".to_owned(), provider)
                .with_max_tokens(None)
                .with_lock_dir(root.join("locks"))
                .with_checkpoint_dir(root.join("checkpoints"))
                .with_spill_dir(root.join("spill"))
                .with_projects_dir(
                    root.parent()
                        .and_then(std::path::Path::parent)
                        .map_or_else(|| root.to_path_buf(), std::path::Path::to_path_buf),
                )
                .with_context_dir(root.join("context"))
                .with_turn_timeout_secs(30)
                .with_tool_timeout_secs(600)
                .with_aux_budget_secs(5)
                .with_models(Arc::new(std::sync::Mutex::new(Vec::new())))
                .with_mcp(Arc::new(sa_core::mcp::Hub::empty()))
                .with_lsp(Arc::new(sa_core::lsp::Hub::new()))
                .with_gate(None),
        ),
    ))
}

fn completed(manager: &Arc<Manager>, session_id: &str, kind: &str) -> usize {
    manager
        .store()
        .events_since(session_id, 0, 1000)
        .expect("events")
        .0
        .iter()
        .filter(|event| event.kind == kind)
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_sessions_in_one_workspace_reach_the_model_at_once() {
    let root = tempfile::tempdir().expect("root");
    let workspace = tempfile::tempdir().expect("workspace");
    let cwd = workspace.path().display().to_string();
    let provider = Arc::new(BarrierProvider {
        barrier: Arc::new(Barrier::new(2)),
    });
    let manager = manager(root.path(), Arc::clone(&provider) as Arc<dyn Provider>);

    let a = manager
        .create_session(&cwd, Some("a".to_owned()), "test")
        .expect("session a")
        .session_id;
    let b = manager
        .create_session(&cwd, Some("b".to_owned()), "test")
        .expect("session b")
        .session_id;

    manager
        .start_turn(&NewTurn::new(&a, "one"))
        .expect("turn a");
    manager
        .start_turn(&NewTurn::new(&b, "two"))
        .expect("turn b");

    // neither stream answers until both are in flight, so both turns finishing is the proof
    // that they overlapped.
    let both = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if completed(&manager, &a, kinds::TURN_COMPLETED) == 1
                && completed(&manager, &b, kinds::TURN_COMPLETED) == 1
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        both.is_ok(),
        "a second session in the same workspace never reached the model"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_gate_admits_one_writer_at_a_time() {
    let dir = tempfile::tempdir().expect("dir");
    let gate = Gate::new(dir.path().join("locks"));
    let workspace = dir.path();

    let held = gate.acquire(workspace).await.expect("first writer");
    assert!(
        gate.try_acquire(workspace).expect("try").is_none(),
        "a held workspace was reported free"
    );
    let waiting = tokio::time::timeout(Duration::from_millis(100), gate.acquire(workspace)).await;
    assert!(
        waiting.is_err(),
        "a second writer was let in while one held it"
    );

    drop(held);
    let again = tokio::time::timeout(Duration::from_secs(2), gate.acquire(workspace))
        .await
        .expect("the gate opens when the writer lets go");
    assert!(again.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_runs_while_a_write_holds_the_workspace() {
    let dir = tempfile::tempdir().expect("dir");
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).expect("workspace");
    std::fs::write(workspace.join("main.rs"), "fn main() {}\n").expect("write");

    let gate = Arc::new(Gate::new(dir.path().join("locks")));
    let tools = GatedTools::new(
        ToolRegistry::new(workspace.clone()),
        Arc::clone(&gate),
        workspace.clone(),
        std::time::Duration::from_secs(600),
    );
    let held = gate.acquire(&workspace).await.expect("gate");

    let read = ToolCall::new(
        "c1".to_owned(),
        "read".to_owned(),
        json!({"path": "main.rs"}).to_string(),
    );
    let outcome = tokio::time::timeout(Duration::from_secs(5), tools.execute(read))
        .await
        .expect("a read must not wait on the gate")
        .expect("read");
    assert!(outcome.output.contains("fn main()"), "{}", outcome.output);

    let write = ToolCall::new(
        "c2".to_owned(),
        "write".to_owned(),
        json!({"path": "note.txt", "content": "x\n"}).to_string(),
    );
    let blocked = tokio::time::timeout(Duration::from_millis(200), tools.execute(write)).await;
    assert!(blocked.is_err(), "a write ran while the workspace was held");

    drop(held);
}
