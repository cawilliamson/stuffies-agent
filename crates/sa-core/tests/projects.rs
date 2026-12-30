//! projects live under `<app_dir>/projects/<group>/<name>` and nothing else may be a session cwd.
#![allow(clippy::expect_used, clippy::panic)]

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
        Arc::new(ManagerConfig {
            host_fingerprint: "test-host".to_owned(),
            provider,
            max_tokens: None,
            lock_dir: app.join("locks"),
            checkpoint_dir: app.join("checkpoints"),
            spill_dir: app.join("spill"),
            projects_dir: app.join("projects"),
            context_dir: app.join("context"),
            turn_timeout_secs: 30,
            aux_budget_secs: 5,
            tool_timeout_secs: 600,
            models: Arc::new(Mutex::new(Vec::new())),
            mcp: Arc::new(sa_core::mcp::Hub::empty()),
            lsp: Arc::new(sa_core::lsp::Hub::new()),
            gate: None,
        }),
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
    let live = manager.list_sessions(false).expect("sessions");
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
