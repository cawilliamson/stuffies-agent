//! projects live under `<app_dir>/projects/<group>/<name>` and nothing else may be a session cwd.
#![expect(clippy::expect_used, reason = "tests assert by panicking")]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use sa_core::llm::Provider;
use sa_core::manager::{Manager, ManagerConfig};
use sa_core::project::{self, ProjectError};
use sa_core::store::Store;
use sa_core::test_model::ScriptedProvider;

fn manager(app: &std::path::Path) -> Arc<Manager> {
    let store = Store::open_in_memory().expect("store");
    let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(Vec::new()));
    Arc::new(Manager::new(
        store,
        Arc::new(
            ManagerConfig::new("test-host".to_owned(), provider)
                .with_max_tokens(None)
                .with_lock_dir(app.join("locks"))
                .with_checkpoint_dir(app.join("checkpoints"))
                .with_spill_dir(app.join("spill"))
                .with_projects_dir(app.join("projects"))
                .with_context_dir(app.join("context"))
                .with_turn_timeout_secs(30)
                .with_tool_timeout_secs(600)
                .with_aux_budget_secs(5)
                .with_models(Arc::new(Mutex::new(Vec::new())))
                .with_mcp(Arc::new(sa_core::mcp::Hub::empty()))
                .with_lsp(Arc::new(sa_core::lsp::Hub::new()))
                .with_gate(None),
        ),
    ))
}

fn app_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("tempdir")
}

#[test]
fn a_session_can_only_be_created_in_a_project() {
    let app = app_dir();
    let manager = manager(app.path());
    let project =
        project::create(&app.path().join("projects"), "work", "sa", None).expect("create");
    let outside = tempfile::tempdir().expect("outside");

    let refused = manager
        .create_session(outside.path().to_str().expect("utf8"), None, "test")
        .expect_err("outside projects");
    assert!(
        refused.to_string().contains("not a project"),
        "the refusal names the rule: {refused}"
    );

    let ok = manager
        .create_session(project.path.to_str().expect("utf8"), None, "test")
        .expect("inside projects");
    assert_ne!(ok.session_id, "");
}

#[test]
fn moving_a_session_outside_projects_is_refused() {
    let app = app_dir();
    let manager = manager(app.path());
    let projects = app.path().join("projects");
    let one = project::create(&projects, "work", "one", None).expect("create");
    let two = project::create(&projects, "work", "two", None).expect("create");
    let outside = tempfile::tempdir().expect("outside");
    let session = manager
        .create_session(one.path.to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    assert!(
        manager
            .set_cwd(&session, outside.path().to_str().expect("utf8"))
            .is_err(),
        "a path outside projects is refused"
    );
    let moved = manager
        .set_cwd(&session, two.path.to_str().expect("utf8"))
        .expect("another project");
    assert_eq!(
        PathBuf::from(moved),
        std::fs::canonicalize(&two.path).expect("canonical")
    );
}

#[test]
fn listing_projects_is_grouped_and_sorted() {
    let app = app_dir();
    let projects = app.path().join("projects");
    for (group, name) in [("work", "b"), ("home", "c"), ("work", "a")] {
        project::create(&projects, group, name, None).expect("create");
    }
    let keys: Vec<String> = manager(app.path())
        .list_projects()
        .iter()
        .map(project::Project::key)
        .collect();
    assert_eq!(keys, ["home/c", "work/a", "work/b"]);
}

#[test]
fn deleting_a_project_closes_its_sessions() {
    let app = app_dir();
    let root = app.path().join("projects");
    let manager = manager(app.path());
    let project = project::create(&root, "work", "sa", None).expect("create");
    let session = manager
        .create_session(project.path.to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    manager
        .delete_project("work", "sa")
        .expect("delete project while its session is open");
    assert!(!project.path.exists());
    let live = manager.list_sessions().expect("sessions");
    assert!(
        live.iter().all(|row| row.id != session),
        "the project's sessions are retired with it"
    );
}

#[test]
fn context_groups_are_not_project_groups() {
    let app = app_dir();
    let root = app.path().join("projects");
    std::fs::create_dir_all(app.path().join("context/work")).expect("context dir");
    std::fs::create_dir_all(app.path().join("context/_global")).expect("global dir");
    project::create(&root, "personal", "one", None).expect("create");
    let keys = manager(app.path()).list_projects();
    assert_eq!(keys.len(), 1);
    assert_eq!(
        manager(app.path()).project_groups(),
        ["personal"],
        "a context directory does not conjure a group on a host with no such project group"
    );
}

#[test]
fn project_entry_counts_skip_git() {
    let app = app_dir();
    let root = app.path().join("projects");
    let project = project::create(&root, "work", "sa", None).expect("create");
    std::fs::create_dir_all(project.path.join("src")).expect("src");
    std::fs::create_dir_all(project.path.join(".git")).expect("git");
    std::fs::write(project.path.join("README.md"), "hello\n").expect("write");
    std::fs::write(project.path.join("src/lib.rs"), "pub fn hi() {}\n").expect("write");
    std::fs::write(project.path.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write");
    assert_eq!(project::count_entries(&project.path), (2, 1));
}

#[test]
fn adding_an_existing_project_is_refused() {
    let app = app_dir();
    let root = app.path().join("projects");
    project::create(&root, "work", "sa", None).expect("create");
    let err = project::create(&root, "work", "sa", None).expect_err("exists");
    assert!(matches!(err, ProjectError::Exists(_)), "{err}");
    assert!(project::create(&root, "..", "sa", None).is_err());
    assert!(project::create(&root, "work", "../sa", None).is_err());
}

fn git_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "spec@test"]);
    git(&["config", "user.name", "spec"]);
    dir
}

fn commit_all(dir: &std::path::Path, message: &str) -> String {
    for args in [&["add", "-A"][..], &["commit", "-qm", message][..]] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    }
    let output = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("git");
    String::from_utf8(output.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

fn cloned_project() -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
    let source = git_repo();
    std::fs::write(source.path().join("file.txt"), "one\n").expect("write");
    std::fs::write(source.path().join("old.txt"), "old\n").expect("write");
    commit_all(source.path(), "one");
    let app = app_dir();
    let root = app.path().join("projects");
    let project = project::create(
        &root,
        "work",
        "demo",
        Some(source.path().to_str().expect("utf8")),
    )
    .expect("clone");
    (source, app, project.path)
}

#[test]
fn update_fast_forwards_a_clean_project() {
    let (source, _app, path) = cloned_project();
    std::fs::write(source.path().join("file.txt"), "two\n").expect("write");
    std::fs::write(source.path().join("new.txt"), "new\n").expect("write");
    std::fs::remove_file(source.path().join("old.txt")).expect("remove");
    let latest = commit_all(source.path(), "two");

    let outcome = project::update(&path).expect("update");
    assert!(
        matches!(outcome, project::Update::Updated { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("file.txt")).expect("read"),
        "two\n"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("new.txt")).expect("read"),
        "new\n"
    );
    assert!(
        !path.join("old.txt").exists(),
        "deleted upstream file is removed"
    );
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&path)
        .output()
        .expect("git");
    assert_eq!(String::from_utf8(head.stdout).expect("utf8").trim(), latest);
    assert!(matches!(
        project::update(&path).expect("second update"),
        project::Update::UpToDate
    ));
}

#[test]
fn update_leaves_a_dirty_worktree_alone() {
    let (source, _app, path) = cloned_project();
    std::fs::write(source.path().join("file.txt"), "upstream\n").expect("write");
    let latest = commit_all(source.path(), "upstream");
    std::fs::write(path.join("file.txt"), "local change\n").expect("write");

    let outcome = project::update(&path).expect("update");
    assert_eq!(outcome, project::Update::Dirty);
    assert_eq!(
        std::fs::read_to_string(path.join("file.txt")).expect("read"),
        "local change\n",
        "pending local changes are never overwritten"
    );
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&path)
        .output()
        .expect("git");
    assert_ne!(String::from_utf8(head.stdout).expect("utf8").trim(), latest);

    // an untracked file also makes the project dirty, so it cannot be trampled by a checkout.
    std::fs::write(path.join("file.txt"), "one\n").expect("restore");
    std::fs::write(path.join("notes.txt"), "mine\n").expect("untracked");
    assert_eq!(
        project::update(&path).expect("update"),
        project::Update::Dirty
    );
    assert_eq!(
        std::fs::read_to_string(path.join("notes.txt")).expect("read"),
        "mine\n"
    );
}

#[test]
fn update_refuses_to_rewrite_a_diverged_branch() {
    let (source, _app, path) = cloned_project();
    std::fs::write(source.path().join("file.txt"), "upstream\n").expect("write");
    commit_all(source.path(), "upstream");

    for args in [
        &["config", "user.email", "spec@test"][..],
        &["config", "user.name", "spec"][..],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&path)
            .status()
            .expect("git");
        assert!(status.success());
    }
    std::fs::write(path.join("file.txt"), "local\n").expect("write");
    commit_all(&path, "local");

    assert_eq!(
        project::update(&path).expect("update"),
        project::Update::Diverged
    );
    assert_eq!(
        std::fs::read_to_string(path.join("file.txt")).expect("read"),
        "local\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn updating_runs_in_the_background_and_notifies() {
    let (source, app, path) = cloned_project();
    std::fs::write(source.path().join("file.txt"), "two\n").expect("write");
    let latest = commit_all(source.path(), "two");
    let _ = path;
    let manager = manager(app.path());
    let (conn, mut rx) = manager.register_connection().expect("connection");
    let job = manager
        .start_update(conn, "work", "demo")
        .expect("start update");
    assert!(!job.is_empty(), "the job id comes back immediately");
    let frame = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("notification within deadline")
        .expect("notification");
    assert_eq!(
        frame.get("method").and_then(serde_json::Value::as_str),
        Some("project.update.done"),
        "{frame}"
    );
    assert_eq!(
        frame
            .pointer("/params/job_id")
            .and_then(serde_json::Value::as_str),
        Some(job.as_str())
    );
    assert_eq!(
        frame
            .pointer("/params/status")
            .and_then(serde_json::Value::as_str),
        Some("updated")
    );
    assert_eq!(
        frame
            .pointer("/params/to")
            .and_then(serde_json::Value::as_str),
        Some(latest.as_str())
    );
}

#[test]
fn update_ignores_a_plain_directory() {
    let app = app_dir();
    let root = app.path().join("projects");
    let project = project::create(&root, "work", "plain", None).expect("create");
    assert_eq!(
        project::update(&project.path).expect("update"),
        project::Update::NotRepository
    );
}

#[test]
fn a_project_can_be_cloned_from_a_repository() {
    let source = tempfile::tempdir().expect("source");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(source.path())
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "spec@test"]);
    git(&["config", "user.name", "spec"]);
    std::fs::write(source.path().join("README.md"), "hello\n").expect("write");
    git(&["add", "-A"]);
    git(&["commit", "-qm", "initial"]);

    let app = app_dir();
    let root = app.path().join("projects");
    let url = source.path().to_str().expect("utf8");
    let mut stages = Vec::new();
    let created = project::create_with_progress(&root, "work", "cloned", Some(url), |stage| {
        stages.push(stage.to_owned());
    })
    .expect("clone");
    assert_eq!(stages, ["fetching", "checking out", "done"]);
    assert_eq!(
        std::fs::read_to_string(created.path.join("README.md")).expect("read"),
        "hello\n"
    );
    assert!(
        created.path.join(".git").exists(),
        "the clone carries its repository"
    );
}
