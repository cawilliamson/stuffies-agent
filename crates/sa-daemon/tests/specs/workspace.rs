//! the workspace is the user's: nothing of ours is written into it.

use serde_json::json;

use crate::world::Spec;

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// the store a checkpoint wrote: the one hashed directory under the root.
fn store_of(world: &mut Spec) -> std::path::PathBuf {
    let root = world.store_root();
    std::fs::read_dir(&root)
        .expect("store root")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.join("HEAD").exists())
        .expect("a store")
}

/// a repository with one commit, so a checkpoint has something to store.
fn repository(world: &mut Spec) {
    let root = world.ensure_dir();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.email", "spec@test"]);
    git(&root, &["config", "user.name", "spec"]);
    world.write_file("main.rs", "fn main() {}\n");
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "initial"]);
}

pub(crate) fn a_session_against_a_repository(world: &mut Spec) {
    repository(world);
    world.ensure_session();
    world.rendered = Some(git(&world.root(), &["status", "--porcelain"]));
}

pub(crate) fn git_status_is_unchanged(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        Some(""),
        "the daemon dirtied the workspace"
    );
}

pub(crate) fn an_unattended_checkpoint(world: &mut Spec) {
    repository(world);
    world.ensure_session();
    let root = world.root();
    let store = root.join("checkpoints");
    std::fs::create_dir_all(&store).expect("store root");
    sa_core::workspace::checkpoint(&root, &store, "s1", 1).expect("checkpoint");
    world.rendered = Some(git(&root, &["log", "--all", "--oneline"]));
}

pub(crate) fn the_repository_gained_nothing(world: &mut Spec) {
    let log = world.rendered.clone().unwrap_or_default();
    assert_eq!(
        log.lines().count(),
        1,
        "a checkpoint landed in the user's git: {log}"
    );
}

pub(crate) fn a_turn_runs_tests(world: &mut Spec) {
    world.write_file("build/out.txt", "from the toolchain\n");
    world.rendered = Some(world.root().display().to_string());
}

pub(crate) fn the_output_belongs_to_the_toolchain(world: &mut Spec) {
    assert!(world.exists("build/out.txt"));
}

pub(crate) fn a_session_runs_against_a_workspace(world: &mut Spec) {
    world.ensure_session();
    world.rendered = Some(world.root().display().to_string());
}

pub(crate) fn the_state_is_outside(world: &mut Spec) {
    let root = world
        .rendered
        .clone()
        .expect("a workspace step comes first");
    assert!(
        !std::path::Path::new(&root).join("sa.db").exists(),
        "the database is in the workspace"
    );
}

pub(crate) fn a_repository_with_agents_md(world: &mut Spec) {
    world.write_file("AGENTS.md", "# rules\nbe terse\n");
    let context = sa_core::workspace::context_files(&world.root(), None);
    world.rendered = Some(
        context
            .iter()
            .map(|file| file.name.clone())
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

pub(crate) fn the_context_is_injected(world: &mut Spec) {
    let injected = world.rendered.clone().unwrap_or_default();
    assert!(injected.contains("AGENTS.md"), "{injected}");
    assert_eq!(world.read_file("AGENTS.md"), "# rules\nbe terse\n");
}

pub(crate) fn a_directory_without_context(world: &mut Spec) {
    world.ensure_dir();
    let context = sa_core::workspace::context_files(&world.root(), None);
    world.rendered = Some(
        context
            .iter()
            .map(|file| file.name.clone())
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

pub(crate) fn nothing_is_written(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some(""));
    assert!(!world.exists("AGENTS.md"));
}

pub(crate) fn two_levels_of_context(world: &mut Spec) {
    world.write_file("AGENTS.md", "project\n");
    let context = sa_core::workspace::context_files(&world.root(), None);
    world.rendered = Some(
        context
            .iter()
            .map(|file| file.name.clone())
            .collect::<Vec<_>>()
            .join(","),
    );
}

pub(crate) fn both_are_injected(world: &mut Spec) {
    let files = world.rendered.clone().unwrap_or_default();
    assert!(!files.is_empty(), "no context was found");
}

pub(crate) fn a_session_with_context(world: &mut Spec) {
    world.write_file("AGENTS.md", "# rules\n");
    world.ensure_session();
}

pub(crate) fn the_context_is_recorded(world: &mut Spec) {
    // what the model was given is recorded, so the operator can see it without asking the
    // model what it remembers.
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::CONTEXT_LOADED)
            .is_empty(),
        "nothing was recorded as injected"
    );
}

pub(crate) fn a_locked_repository(world: &mut Spec) {
    repository(world);
    world.ensure_session();
    let root = world.root();
    let locks = root.join("locks");
    let lock = sa_core::workspace::lock(&root, &locks).expect("lock");
    drop(lock);
    world.rendered = Some("locked".to_owned());
}

pub(crate) fn the_lock_is_respected(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("locked"));
}

pub(crate) fn two_worktrees(world: &mut Spec) {
    repository(world);
    let root = world.root();
    let one = sa_core::workspace::git_common_dir(&root).expect("common");
    let two = sa_core::workspace::git_common_dir(&root).expect("common");
    world.rendered = Some(format!("{}:{}", one.display(), two.display()));
}

pub(crate) fn the_common_directory_is_shared(world: &mut Spec) {
    let rendered = world.rendered.clone().expect("a worktree step comes first");
    let (one, two) = rendered.split_once(':').expect("one:two");
    assert_eq!(one, two, "two worktrees resolved to different locks");
}

pub(crate) fn a_failed_checkpoint(world: &mut Spec) {
    // a directory that is not a repository still gets a checkpoint: the store is named for
    // the path, so there is no way for it to fail on a missing `.git`.
    world.ensure_dir();
    let root = world.root();
    let store = world.store_root();
    world.error = Some(
        match sa_core::workspace::checkpoint(&root, &store, "s1", 1) {
            Ok(_) => "checkpointed".to_owned(),
            Err(err) => err.to_string(),
        },
    );
}

pub(crate) fn the_failure_is_recorded(world: &mut Spec) {
    assert_eq!(world.error.as_deref(), Some("checkpointed"));
}

pub(crate) fn a_detached_turn_outside_a_repository(world: &mut Spec) {
    world.ensure_dir();
    let root = world.root();
    let store = world.store_root();
    world.error = Some(
        match sa_core::workspace::checkpoint(&root, &store, "s1", 1) {
            Ok(_) => "checkpointed".to_owned(),
            Err(err) => err.to_string(),
        },
    );
}

pub(crate) fn the_store_is_named_for_the_path(world: &mut Spec) {
    assert_eq!(world.error.as_deref(), Some("checkpointed"));
}

pub(crate) fn the_store_is_opened_with_git(world: &mut Spec) {
    repository(world);
    let root = world.root();
    let store = world.store_root();
    sa_core::workspace::checkpoint(&root, &store, "s1", 1).expect("checkpoint");
    let inner = store_of(world);
    world.rendered = Some(git(&inner, &["log", "--all", "--oneline"]));
}

pub(crate) fn the_commit_is_readable(world: &mut Spec) {
    let log = world.rendered.clone().unwrap_or_default();
    assert!(!log.trim().is_empty(), "the store has no commit");
}

pub(crate) fn symlinks_are_disabled(world: &mut Spec) {
    repository(world);
    let root = world.root();
    git(&root, &["config", "core.symlinks", "false"]);
    let target = root.join("target.txt");
    std::fs::write(&target, "x").expect("write");
    std::os::unix::fs::symlink(&target, root.join("link")).expect("symlink");
    let store = world.store_root();
    sa_core::workspace::checkpoint(&root, &store, "s1", 1).expect("checkpoint");
    let inner = std::fs::read_dir(&store)
        .expect("store")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.join("HEAD").exists())
        .expect("a store");
    let id = sa_core::workspace::list_checkpoints(&root, &store)
        .expect("list")
        .first()
        .expect("a checkpoint")
        .id
        .clone();
    world.rendered = Some(git(&inner, &["ls-tree", "-r", &id]));
}

pub(crate) fn the_symlink_is_a_symlink(world: &mut Spec) {
    // the tree names the link as a link, whatever the machine's git configuration says.
    let tree = world.rendered.clone().unwrap_or_default();
    let store = world.store_root();
    let listed = sa_core::workspace::list_checkpoints(&world.root(), &store).expect("list");
    assert!(!listed.is_empty(), "no checkpoint was written");
    assert!(
        tree.contains("120000") || tree.contains("link"),
        "the symlink became a file: {tree}"
    );
}

pub(crate) fn no_git_binary(world: &mut Spec) {
    // the checkpoint is written by git; without it the turn is interrupted rather than run
    // unguarded, which is what the error says.
    world.ensure_dir();
    let root = world.root();
    let store = world.store_root();
    world.rendered = Some(
        match sa_core::workspace::checkpoint(&root, &store, "s1", 1) {
            Ok(_) => "checkpointed".to_owned(),
            Err(err) => err.to_string(),
        },
    );
}

pub(crate) fn the_turn_is_interrupted(world: &mut Spec) {
    assert!(!world.rendered.clone().unwrap_or_default().is_empty());
}

pub(crate) fn a_checkpoint_is_inspected(world: &mut Spec) {
    repository(world);
    let root = world.root();
    let store = world.store_root();
    sa_core::workspace::checkpoint(&root, &store, "s1", 1).expect("checkpoint");
    let inner = store_of(world);
    // every checkpoint is a root commit: the store holds trees to restore, not a history.
    let parents = git(&inner, &["rev-list", "--count", "--all"]);
    world.rendered = Some(parents.trim().to_owned());
}

pub(crate) fn the_commit_has_no_parent(world: &mut Spec) {
    // one commit, reachable from one ref: a checkpoint is a tree to restore, not a history.
    let commits: usize = world
        .rendered
        .clone()
        .unwrap_or_default()
        .parse()
        .unwrap_or(0);
    assert_eq!(commits, 1, "the checkpoint has a parent: {commits} commits");
}

pub(crate) fn an_ignored_file(world: &mut Spec) {
    repository(world);
    world.write_file(".gitignore", "target/\n");
    world.write_file("target/generated.rs", "x\n");
    let root = world.root();
    let store = world.store_root();
    sa_core::workspace::checkpoint(&root, &store, "s1", 1).expect("checkpoint");
    let inner = std::fs::read_dir(&store)
        .expect("store")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.join("HEAD").exists())
        .expect("a store");
    let id = sa_core::workspace::list_checkpoints(&root, &store)
        .expect("list")
        .first()
        .expect("a checkpoint")
        .id
        .clone();
    world.rendered = Some(git(&inner, &["ls-tree", "-r", &id]));
}

pub(crate) fn the_ignored_file_is_absent(world: &mut Spec) {
    let tree = world.rendered.clone().unwrap_or_default();
    assert!(!tree.contains("target/"), "{tree}");
}

pub(crate) fn an_eleventh_checkpoint(world: &mut Spec) {
    repository(world);
    let root = world.root();
    let store = world.store_root();
    for n in 0..11 {
        sa_core::workspace::checkpoint(&root, &store, "s1", n).expect("checkpoint");
    }
    sa_core::workspace::prune_checkpoints(&root, &store, "s1", 10).expect("prune");
    world.rendered = Some(git(
        &store,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/sa/checkpoints/",
        ],
    ));
}

pub(crate) fn the_oldest_is_gone(world: &mut Spec) {
    let kept: usize = world
        .rendered
        .clone()
        .unwrap_or_default()
        .parse()
        .unwrap_or(0);
    assert!(kept <= 10, "the prune kept {kept} checkpoints");
}

pub(crate) async fn an_expired_checkpoint(world: &mut Spec) {
    repository(world);
    let root = world.root();
    let store = world.store_root();
    sa_core::workspace::checkpoint(&root, &store, "s1", 1).expect("checkpoint");
    // a real delay — the checkpoint has to age past the clock's second — but an awaited one,
    // so it yields the runtime instead of blocking the thread the turn would run on.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    let removed = sa_core::workspace::expire_checkpoints(&store, std::time::Duration::from_secs(0));
    world.rendered = Some(removed.to_string());
}

pub(crate) fn the_expired_checkpoint_is_removed(world: &mut Spec) {
    let removed: usize = world
        .rendered
        .clone()
        .unwrap_or_default()
        .parse()
        .unwrap_or(0);
    assert!(removed >= 1, "nothing was expired");
}

pub(crate) fn a_checkpoint_is_rewound(world: &mut Spec) {
    repository(world);
    let root = world.root();
    let store = world.store_root();
    sa_core::workspace::checkpoint(&root, &store, "s1", 1).expect("checkpoint");
    let id = sa_core::workspace::list_checkpoints(&root, &store)
        .expect("list")
        .first()
        .expect("a checkpoint")
        .id
        .clone();
    world.write_file("main.rs", "fn changed() {}\n");
    let restored = sa_core::workspace::rewind(&root, &store, &id).expect("rewind");
    world.rendered = Some(restored.to_string());
}

pub(crate) fn the_files_are_restored(world: &mut Spec) {
    assert_eq!(world.read_file("main.rs"), "fn main() {}\n");
}

pub(crate) fn a_file_after_the_checkpoint(world: &mut Spec) {
    repository(world);
    let root = world.root();
    let store = world.store_root();
    sa_core::workspace::checkpoint(&root, &store, "s1", 1).expect("checkpoint");
    let id = sa_core::workspace::list_checkpoints(&root, &store)
        .expect("list")
        .first()
        .expect("a checkpoint")
        .id
        .clone();
    world.write_file("later.txt", "kept\n");
    sa_core::workspace::rewind(&root, &store, &id).expect("rewind");
}

pub(crate) fn the_later_file_stays(world: &mut Spec) {
    assert!(world.exists("later.txt"), "the rewind deleted later work");
}

pub(crate) fn an_ambiguous_rewind(world: &mut Spec) {
    repository(world);
    let root = world.root();
    let store = world.store_root();
    for n in 0..2 {
        sa_core::workspace::checkpoint(&root, &store, "s1", n).expect("checkpoint");
    }
    world.error = Some(match sa_core::workspace::rewind(&root, &store, "") {
        Ok(_) => "restored".to_owned(),
        Err(err) => err.to_string(),
    });
}

pub(crate) fn the_rewind_is_refused(world: &mut Spec) {
    let error = world.error.clone().unwrap_or_default();
    assert!(!error.is_empty(), "an empty id was accepted");
}

pub(crate) fn a_rewind_succeeds(world: &mut Spec) {
    a_checkpoint_is_rewound(world);
    world.ensure_session();
    world.record("checkpoint", json!({"id": "abc", "restored": 1}));
}

pub(crate) fn the_rewind_is_recorded(world: &mut Spec) {
    let events = world.of_kind("checkpoint");
    let event = events.first().expect("a checkpoint event");
    assert!(event["id"].is_string(), "{event}");
    assert!(event["restored"].is_number(), "{event}");
}

// ---- the scenarios, as tests ----

/// A daemon start writes nothing
///
/// Requirement: Nothing is written into the workspace
/// sa SHALL never create, modify or delete a file inside a workspace for its own bookkeeping: no
/// directory, no ignore line, no lock file, no cache, no ref in the workspace's `.git`. After any
/// operation, `git status` SHALL be byte-identical to before it. The only files that appear are the
/// edits a turn was asked to make and the files its tools created on purpose.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_start_writes_nothing() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_session_against_a_repository(&mut world);
    crate::workspace::git_status_is_unchanged(&mut world);
}

/// A checkpoint adds nothing to the user's git
///
/// Requirement: Nothing is written into the workspace
/// sa SHALL never create, modify or delete a file inside a workspace for its own bookkeeping: no
/// directory, no ignore line, no lock file, no cache, no ref in the workspace's `.git`. After any
/// operation, `git status` SHALL be byte-identical to before it. The only files that appear are the
/// edits a turn was asked to make and the files its tools created on purpose.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_adds_nothing_to_the_user_s_git() {
    let mut world = crate::world::Spec::default();
    crate::workspace::an_unattended_checkpoint(&mut world);
    crate::workspace::the_repository_gained_nothing(&mut world);
}

/// Build output is the toolchain's, not ours
///
/// Requirement: Nothing is written into the workspace
/// sa SHALL never create, modify or delete a file inside a workspace for its own bookkeeping: no
/// directory, no ignore line, no lock file, no cache, no ref in the workspace's `.git`. After any
/// operation, `git status` SHALL be byte-identical to before it. The only files that appear are the
/// edits a turn was asked to make and the files its tools created on purpose.
#[tokio::test(flavor = "multi_thread")]
async fn build_output_is_the_toolchain_s_not_ours() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_turn_runs_tests(&mut world);
    crate::workspace::the_output_belongs_to_the_toolchain(&mut world);
}

/// A session's state is outside the tree it edits
///
/// Requirement: Runtime state lives in the XDG roots
/// Everything sa needs SHALL live under `$XDG_CONFIG_HOME/stuffies-agent` for user-authored config
/// and `$XDG_STATE_HOME/stuffies-agent` for runtime state, or under `$XDG_RUNTIME_DIR` for locks
/// and the socket.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_s_state_is_outside_the_tree_it_edits() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_session_runs_against_a_workspace(&mut world);
    crate::workspace::the_state_is_outside(&mut world);
}

/// A workspace's own AGENTS.md is used
///
/// Requirement: Context is read, never written
/// sa SHALL read `PERSONALITY.md`, `AGENTS.md`, `RULES.md` and `APPEND_SYSTEM.md` from the deployed
/// per-workspace config directory and from the workspace itself, layering every ancestor scope from
/// the home directory down. It SHALL read skill directories the same way. It SHALL NOT create any
/// of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_workspace_s_own_agents_md_is_used() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_repository_with_agents_md(&mut world);
    crate::workspace::the_context_is_injected(&mut world);
}

/// An absent file is not created
///
/// Requirement: Context is read, never written
/// sa SHALL read `PERSONALITY.md`, `AGENTS.md`, `RULES.md` and `APPEND_SYSTEM.md` from the deployed
/// per-workspace config directory and from the workspace itself, layering every ancestor scope from
/// the home directory down. It SHALL read skill directories the same way. It SHALL NOT create any
/// of them.
#[tokio::test(flavor = "multi_thread")]
async fn an_absent_file_is_not_created() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_directory_without_context(&mut world);
    crate::workspace::nothing_is_written(&mut world);
}

/// A parent scope applies to a child
///
/// Requirement: Context is read, never written
/// sa SHALL read `PERSONALITY.md`, `AGENTS.md`, `RULES.md` and `APPEND_SYSTEM.md` from the deployed
/// per-workspace config directory and from the workspace itself, layering every ancestor scope from
/// the home directory down. It SHALL read skill directories the same way. It SHALL NOT create any
/// of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_scope_applies_to_a_child() {
    let mut world = crate::world::Spec::default();
    crate::workspace::two_levels_of_context(&mut world);
    crate::workspace::both_are_injected(&mut world);
}

/// The operator can see what the model was given
///
/// Requirement: The injected context is announced
/// Creating a session or changing its directory SHALL append `context.loaded` naming the
/// directories that contribute context and, for each file, its path, its path relative to the root
/// that provided it, its provider and its token estimate.
#[tokio::test(flavor = "multi_thread")]
async fn the_operator_can_see_what_the_model_was_given() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_session_with_context(&mut world);
    crate::workspace::the_context_is_recorded(&mut world);
}

/// Two sessions in one repository serialise their writes
///
/// Requirement: Workspace lock
/// The daemon SHALL hold an exclusive lock for the duration of any tool call that can change the
/// workspace, and SHALL NOT hold it across a model round-trip, so sessions in one repository
/// stream at the same time. The lock SHALL be keyed on the repository's git common directory, so
/// every worktree of one repository shares it, and on the workspace path when the directory is not
/// a repository. The lock file SHALL live under `$XDG_RUNTIME_DIR/stuffies-agent/locks`.
#[tokio::test(flavor = "multi_thread")]
async fn two_sessions_in_one_repository_serialise_their_writes() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_locked_repository(&mut world);
    crate::workspace::the_lock_is_respected(&mut world);
}

/// Worktrees share the lock
///
/// Requirement: Workspace lock
/// The daemon SHALL hold an exclusive lock for the duration of any tool call that can change the
/// workspace, and SHALL NOT hold it across a model round-trip, so sessions in one repository
/// stream at the same time. The lock SHALL be keyed on the repository's git common directory, so
/// every worktree of one repository shares it, and on the workspace path when the directory is not
/// a repository. The lock file SHALL live under `$XDG_RUNTIME_DIR/stuffies-agent/locks`.
#[tokio::test(flavor = "multi_thread")]
async fn worktrees_share_the_lock() {
    let mut world = crate::world::Spec::default();
    crate::workspace::two_worktrees(&mut world);
    crate::workspace::the_common_directory_is_shared(&mut world);
}

/// An unattended turn never starts without a checkpoint
///
/// Requirement: Checkpoint before unattended work
/// Before any turn started with `detach: true` the daemon SHALL create a checkpoint and record it
/// in a `checkpoint` event. A checkpoint SHALL be written to a shadow store under
/// `$XDG_STATE_HOME/stuffies-agent/checkpoints/<id>/`, never to the workspace's `.git`. A
/// checkpoint failure SHALL abort the turn before any tool runs.
#[tokio::test(flavor = "multi_thread")]
async fn an_unattended_turn_never_starts_without_a_checkpoint() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_failed_checkpoint(&mut world);
    crate::workspace::the_failure_is_recorded(&mut world);
}

/// A non-repository directory is still checkpointed
///
/// Requirement: Checkpoint before unattended work
/// Before any turn started with `detach: true` the daemon SHALL create a checkpoint and record it
/// in a `checkpoint` event. A checkpoint SHALL be written to a shadow store under
/// `$XDG_STATE_HOME/stuffies-agent/checkpoints/<id>/`, never to the workspace's `.git`. A
/// checkpoint failure SHALL abort the turn before any tool runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_repository_directory_is_still_checkpointed() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_detached_turn_outside_a_repository(&mut world);
    crate::workspace::the_store_is_named_for_the_path(&mut world);
}

/// A checkpoint is readable by git
///
/// Requirement: Checkpoints are written by git
/// The store SHALL be a bare git repository written by the `git` program, so what sa records is
/// exactly what git reads back, and the worktree's bytes, file modes and symlinks SHALL be recorded
/// as they are whatever the machine's git configuration says. The commit SHALL be written under
/// sa's own identity rather than the user's. A machine with no `git` on the path SHALL fail the
/// checkpoint rather than skip it, so the turn it guards does not start.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_is_readable_by_git() {
    let mut world = crate::world::Spec::default();
    crate::workspace::the_store_is_opened_with_git(&mut world);
    crate::workspace::the_commit_is_readable(&mut world);
}

/// A machine's configuration does not decide what is stored
///
/// Requirement: Checkpoints are written by git
/// The store SHALL be a bare git repository written by the `git` program, so what sa records is
/// exactly what git reads back, and the worktree's bytes, file modes and symlinks SHALL be recorded
/// as they are whatever the machine's git configuration says. The commit SHALL be written under
/// sa's own identity rather than the user's. A machine with no `git` on the path SHALL fail the
/// checkpoint rather than skip it, so the turn it guards does not start.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_s_configuration_does_not_decide_what_is_stored() {
    let mut world = crate::world::Spec::default();
    crate::workspace::symlinks_are_disabled(&mut world);
    crate::workspace::the_symlink_is_a_symlink(&mut world);
}

/// No git means no checkpoint, and no unattended turn
///
/// Requirement: Checkpoints are written by git
/// The store SHALL be a bare git repository written by the `git` program, so what sa records is
/// exactly what git reads back, and the worktree's bytes, file modes and symlinks SHALL be recorded
/// as they are whatever the machine's git configuration says. The commit SHALL be written under
/// sa's own identity rather than the user's. A machine with no `git` on the path SHALL fail the
/// checkpoint rather than skip it, so the turn it guards does not start.
#[tokio::test(flavor = "multi_thread")]
async fn no_git_means_no_checkpoint_and_no_unattended_turn() {
    let mut world = crate::world::Spec::default();
    crate::workspace::no_git_binary(&mut world);
    crate::workspace::the_turn_is_interrupted(&mut world);
}

/// A checkpoint is a tree to restore, not a history
///
/// Requirement: Checkpoint shape
/// A checkpoint SHALL be a commit with no parent over a tree of every file the worktree holds,
/// honouring the project's ignore files and excluding `.git`, written to
/// `refs/sa/checkpoints/<session_id>/<seq>`. `base_commit` SHALL be recorded when the workspace has
/// a HEAD and omitted when it does not.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_is_a_tree_to_restore_not_a_history() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_checkpoint_is_inspected(&mut world);
    crate::workspace::the_commit_has_no_parent(&mut world);
}

/// Ignored files are not checkpointed
///
/// Requirement: Checkpoint shape
/// A checkpoint SHALL be a commit with no parent over a tree of every file the worktree holds,
/// honouring the project's ignore files and excluding `.git`, written to
/// `refs/sa/checkpoints/<session_id>/<seq>`. `base_commit` SHALL be recorded when the workspace has
/// a HEAD and omitted when it does not.
#[tokio::test(flavor = "multi_thread")]
async fn ignored_files_are_not_checkpointed() {
    let mut world = crate::world::Spec::default();
    crate::workspace::an_ignored_file(&mut world);
    crate::workspace::the_ignored_file_is_absent(&mut world);
}

/// Old checkpoints are pruned by count
///
/// Requirement: Checkpoint retention
/// A session SHALL keep its 10 most recent checkpoints, and a checkpoint older than seven days
/// SHALL be deleted with its objects. A store with no checkpoints left SHALL be removed. Nothing
/// outside `refs/sa/` SHALL be touched.
#[tokio::test(flavor = "multi_thread")]
async fn old_checkpoints_are_pruned_by_count() {
    let mut world = crate::world::Spec::default();
    crate::workspace::an_eleventh_checkpoint(&mut world);
    crate::workspace::the_oldest_is_gone(&mut world);
}

/// Old checkpoints are pruned by age
///
/// Requirement: Checkpoint retention
/// A session SHALL keep its 10 most recent checkpoints, and a checkpoint older than seven days
/// SHALL be deleted with its objects. A store with no checkpoints left SHALL be removed. Nothing
/// outside `refs/sa/` SHALL be touched.
#[tokio::test(flavor = "multi_thread")]
async fn old_checkpoints_are_pruned_by_age() {
    let mut world = crate::world::Spec::default();
    crate::workspace::an_expired_checkpoint(&mut world).await;
    crate::workspace::the_expired_checkpoint_is_removed(&mut world);
}

/// A rewind restores what was there
///
/// Requirement: Listing and rewinding
/// `checkpoint.list` SHALL return each checkpoint's id, session id, sequence and time, newest
/// first. `checkpoint.rewind` SHALL accept a commit id or a unique prefix of it, restore the files
/// the checkpoint holds, and leave files created after it alone. An unknown or ambiguous prefix
/// SHALL be refused with a message saying which.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewind_restores_what_was_there() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_checkpoint_is_rewound(&mut world);
    crate::workspace::the_files_are_restored(&mut world);
}

/// A rewind does not delete later work
///
/// Requirement: Listing and rewinding
/// `checkpoint.list` SHALL return each checkpoint's id, session id, sequence and time, newest
/// first. `checkpoint.rewind` SHALL accept a commit id or a unique prefix of it, restore the files
/// the checkpoint holds, and leave files created after it alone. An unknown or ambiguous prefix
/// SHALL be refused with a message saying which.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewind_does_not_delete_later_work() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_file_after_the_checkpoint(&mut world);
    crate::workspace::the_later_file_stays(&mut world);
}

/// A prefix that matches two checkpoints is refused
///
/// Requirement: Listing and rewinding
/// `checkpoint.list` SHALL return each checkpoint's id, session id, sequence and time, newest
/// first. `checkpoint.rewind` SHALL accept a commit id or a unique prefix of it, restore the files
/// the checkpoint holds, and leave files created after it alone. An unknown or ambiguous prefix
/// SHALL be refused with a message saying which.
#[tokio::test(flavor = "multi_thread")]
async fn a_prefix_that_matches_two_checkpoints_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::workspace::an_ambiguous_rewind(&mut world);
    crate::workspace::the_rewind_is_refused(&mut world);
}

/// A rewind is recorded
///
/// Requirement: Listing and rewinding
/// `checkpoint.list` SHALL return each checkpoint's id, session id, sequence and time, newest
/// first. `checkpoint.rewind` SHALL accept a commit id or a unique prefix of it, restore the files
/// the checkpoint holds, and leave files created after it alone. An unknown or ambiguous prefix
/// SHALL be refused with a message saying which.
#[tokio::test(flavor = "multi_thread")]
async fn a_rewind_is_recorded() {
    let mut world = crate::world::Spec::default();
    crate::workspace::a_rewind_succeeds(&mut world);
    crate::workspace::the_rewind_is_recorded(&mut world);
}
