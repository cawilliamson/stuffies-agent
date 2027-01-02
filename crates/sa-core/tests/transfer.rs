//! exact project transfer, handover locks and archive streaming.
#![expect(clippy::expect_used, reason = "tests assert by panicking")]

use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::path::Path;

use sa_core::manager::{Manager, ManagerConfig};
use sa_core::store::Store;
use sa_core::test_model::ScriptedProvider;
use sa_core::transfer::{apply_archive, build_archive};
use std::sync::Arc;

fn manager_at(root: &Path) -> Arc<Manager> {
    let projects = root.join("projects");
    let state = root.join("state");
    std::fs::create_dir_all(&projects).expect("projects");
    Arc::new(Manager::new(
        Store::open(&state.join("sa.db")).expect("store"),
        Arc::new(
            ManagerConfig::new(
                "test-host".to_owned(),
                Arc::new(ScriptedProvider::new(Vec::new())),
            )
            .with_projects_dir(projects)
            .with_context_dir(root.join("context"))
            .with_lock_dir(root.join("run/locks"))
            .with_checkpoint_dir(state.join("checkpoints"))
            .with_spill_dir(state.join("spill"))
            .with_handover_dir(state.join("handover"))
            .with_transfer_dir(state.join("transfers")),
        ),
    ))
}

#[test]
fn archive_sync_is_exact_and_preserves_permissions_symlinks_and_progress() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source");
    let projects = dir.path().join("projects");
    let dest = projects.join("work/demo");
    std::fs::create_dir_all(source.join("dir/empty")).expect("source dirs");
    std::fs::create_dir_all(dest.join("stale")).expect("dest dirs");
    std::fs::write(source.join("run.sh"), "#!/bin/sh\necho hi\n").expect("script");
    std::fs::set_permissions(
        source.join("run.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("mode");
    std::fs::write(source.join("dir/private"), "secret\n").expect("private");
    std::fs::set_permissions(
        source.join("dir/private"),
        std::fs::Permissions::from_mode(0o600),
    )
    .expect("mode");
    std::fs::write(source.join("dir/readonly"), "ro\n").expect("ro");
    std::fs::set_permissions(
        source.join("dir/readonly"),
        std::fs::Permissions::from_mode(0o444),
    )
    .expect("mode");
    symlink("run.sh", source.join("link")).expect("symlink");
    std::fs::create_dir_all(source.join(".git")).expect("git dir");
    std::fs::write(source.join(".git/HEAD"), "ref: refs/heads/main\n").expect("head");
    std::fs::write(dest.join("stale/extra.txt"), "must vanish\n").expect("stale");

    let archive_dir = dir.path().join("archives");
    std::fs::create_dir_all(&archive_dir).expect("archives");
    let archive = archive_dir.join("demo.archive");
    let mut progress_calls = 0_u32;
    let built = build_archive(&source, &archive, |progress| {
        assert!(progress.bytes_done <= progress.bytes_total);
        progress_calls = progress_calls.saturating_add(1);
    })
    .expect("build");
    assert!(built.entries_total >= 6, "{built:?}");
    assert!(progress_calls > 0);
    apply_archive(&archive, &projects, "work", "demo", &built, |_| {}).expect("apply");

    assert!(
        !dest.join("stale").exists(),
        "extra destination files are removed"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("run.sh")).expect("read"),
        "#!/bin/sh\necho hi\n"
    );
    assert_eq!(
        std::fs::metadata(dest.join("run.sh"))
            .expect("mode")
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    assert_eq!(
        std::fs::metadata(dest.join("dir/private"))
            .expect("mode")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(dest.join("dir/readonly"))
            .expect("mode")
            .permissions()
            .mode()
            & 0o777,
        0o444
    );
    assert_eq!(
        std::fs::read_link(dest.join("link")).expect("link"),
        Path::new("run.sh")
    );
    assert!(dest.join("dir/empty").is_dir());
    assert_eq!(
        std::fs::read_to_string(dest.join(".git/HEAD")).expect("head"),
        "ref: refs/heads/main\n"
    );
    // the root directory mode itself is also preserved.
    std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o750)).expect("root");
    let archive2 = archive_dir.join("demo2.archive");
    let built2 = build_archive(&source, &archive2, |_| {}).expect("build");
    apply_archive(&archive2, &projects, "work", "demo", &built2, |_| {}).expect("apply");
    assert_eq!(
        std::fs::metadata(&dest).expect("mode").permissions().mode() & 0o777,
        0o750
    );
}

#[test]
fn export_locks_the_source_and_import_locks_the_target_until_finished() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager_at(dir.path());
    let root = manager.projects_dir().to_path_buf();
    let source = root.join("work/demo");
    std::fs::create_dir_all(&source).expect("project");
    std::fs::write(source.join("file.txt"), "hello\n").expect("write");

    let info = manager
        .transfer_export_begin("work", "demo")
        .expect("export begin");
    assert_eq!(info.entries, 2);
    let err = manager
        .create_session(source.to_str().expect("utf8"), None, "test")
        .expect_err("locked project refuses sessions");
    assert!(err.to_string().contains("locked"), "{err}");
    let (manifest, total) = manager
        .transfer_export_manifest(&info.transfer_id, 0, 100)
        .expect("manifest");
    assert_eq!(total, 2);
    assert!(
        manifest
            .iter()
            .filter(|entry| entry.kind == "file")
            .all(|entry| entry.hash.len() == 64),
        "manifest pages hash their files lazily: {manifest:?}"
    );
    let paths: Vec<String> = manifest
        .iter()
        .filter(|entry| entry.kind == "file")
        .map(|entry| entry.path.clone())
        .collect();
    let bytes = manager
        .transfer_export_select(&info.transfer_id, &paths)
        .expect("select");
    assert!(bytes > 0);
    let first = manager
        .transfer_export_read(&info.transfer_id, 0)
        .expect("read");
    assert_ne!(first, "");
    manager
        .transfer_export_abort(&info.transfer_id)
        .expect("abort");
    let session = manager
        .create_session(source.to_str().expect("utf8"), None, "test")
        .expect("unlocked again");
    let info = manager
        .transfer_export_begin("work", "demo")
        .expect("export begin");
    manager
        .transfer_export_finish(&info.transfer_id)
        .expect("finish removes the remote copy");
    assert!(
        !source.exists(),
        "a handed-back project is removed from remote"
    );
    let live = manager.list_sessions().expect("sessions");
    assert!(
        live.iter().all(|row| row.id != session.session_id),
        "remote sessions for the removed project are retired"
    );
    std::fs::create_dir_all(&source).expect("source for next step");
    std::fs::write(source.join("file.txt"), "hello\n").expect("write source again");

    // import the source archive onto a fresh project on another path and verify the lock.
    let archive = dir.path().join("state/transfers/test.archive");
    let built = build_archive(&source, &archive, |_| {}).expect("build");
    let _ = built;
    let transfer_id = manager
        .transfer_import_begin("work", "fresh")
        .expect("import begin");
    std::fs::create_dir_all(root.join("work/fresh")).expect("target dir");
    let err = manager
        .create_session(
            root.join("work/fresh").to_str().expect("utf8"),
            None,
            "test",
        )
        .expect_err("locked target refuses sessions");
    assert!(err.to_string().contains("locked"), "{err}");
    let bytes = std::fs::read(&archive).expect("archive bytes");
    let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes);
    manager
        .transfer_import_write(&transfer_id, &encoded)
        .expect("write");
    manager
        .transfer_import_finish(&transfer_id)
        .expect("finish");
    assert_eq!(
        std::fs::read_to_string(root.join("work/fresh/file.txt")).expect("read"),
        "hello\n"
    );
    let session = manager
        .create_session(
            root.join("work/fresh").to_str().expect("utf8"),
            None,
            "test",
        )
        .expect("import unlocks target");
    assert_ne!(session.session_id, "");
}

#[test]
fn differential_staging_reuses_unchanged_files_and_transfers_only_changes() {
    use sa_core::transfer::{
        apply_dir_modes, build_manifest, extract_archive, prepare_staging, swap_staging,
        ManifestEntry,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let projects = dir.path().join("projects");
    let local = projects.join("work/demo");
    let remote = dir.path().join("remote");
    std::fs::create_dir_all(&local).expect("local");
    std::fs::create_dir_all(&remote).expect("remote");
    std::fs::write(local.join("same.txt"), "same content\n").expect("same");
    std::fs::write(remote.join("same.txt"), "same content\n").expect("same");
    std::fs::write(local.join("changed.txt"), "old content\n").expect("old");
    std::fs::write(remote.join("changed.txt"), "brand new content\n").expect("new");
    std::fs::write(remote.join("added.txt"), "new file\n").expect("added");
    std::fs::write(local.join("deleted.txt"), "remove me\n").expect("deleted");
    let local_manifest = build_manifest(&local, |_| {}).expect("local manifest");
    let remote_manifest = build_manifest(&remote, |_| {}).expect("remote manifest");
    let staging = projects.join(".sa-transfer-diff");
    let plan = prepare_staging(
        Some(&local),
        &local_manifest,
        &remote_manifest,
        &staging,
        |_| {},
    )
    .expect("prepare");
    let mut needed_paths: Vec<&str> = plan
        .needed
        .iter()
        .filter_map(|raw| {
            let decoded =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, raw).ok()?;
            String::from_utf8(decoded).ok()
        })
        .map(|path| {
            // leak only inside this test for sort friendliness
            Box::leak(path.into_boxed_str()) as &str
        })
        .collect();
    needed_paths.sort_unstable();
    assert_eq!(needed_paths, ["added.txt", "changed.txt"]);
    assert!(staging.join("same.txt").exists());
    assert!(!staging.join("deleted.txt").exists());
    let selected: Vec<ManifestEntry> = remote_manifest
        .iter()
        .filter(|entry| plan.needed.contains(&entry.path))
        .cloned()
        .collect();
    let archive = dir.path().join("diff.archive");
    sa_core::transfer::build_selected_archive(&remote, &selected, &archive, |_| {})
        .expect("selected archive");
    extract_archive(&archive, &staging, |_| {}).expect("extract selected");
    apply_dir_modes(&plan.dir_modes).expect("dir modes");
    swap_staging(&staging, &projects, "work", "demo").expect("swap");
    assert_eq!(
        std::fs::read_to_string(local.join("same.txt")).expect("same"),
        "same content\n"
    );
    assert_eq!(
        std::fs::read_to_string(local.join("changed.txt")).expect("changed"),
        "brand new content\n"
    );
    assert_eq!(
        std::fs::read_to_string(local.join("added.txt")).expect("added"),
        "new file\n"
    );
    assert!(!local.join("deleted.txt").exists());
}

#[test]
fn sync_respects_gitignore_completely_and_keeps_git() {
    let dir = tempfile::tempdir().expect("tempdir");
    let source = dir.path().join("source");
    let projects = dir.path().join("projects");
    let dest = projects.join("work/demo");
    std::fs::create_dir_all(source.join(".git")).expect("git");
    std::fs::write(source.join(".git/HEAD"), "ref: refs/heads/main\n").expect("head");
    std::fs::write(
        source.join(".gitignore"),
        "ignored.txt\nbuild/\n*.log\n!important.log\n",
    )
    .expect("gitignore");
    std::fs::create_dir_all(source.join("dir")).expect("dir");
    std::fs::write(source.join("dir/.gitignore"), "secret*\n").expect("nested");
    std::fs::create_dir_all(source.join("present/empty")).expect("empty dir");
    std::fs::write(source.join("keep.txt"), "keep\n").expect("keep");
    std::fs::write(source.join("ignored.txt"), "ignored\n").expect("ignored");
    std::fs::create_dir_all(source.join("build")).expect("build dir");
    std::fs::write(source.join("build/out.o"), "object\n").expect("object");
    std::fs::write(source.join("debug.log"), "debug\n").expect("log");
    std::fs::write(source.join("important.log"), "important\n").expect("important log");
    std::fs::write(source.join("dir/keep.txt"), "nested keep\n").expect("nested keep");
    std::fs::write(source.join("dir/secret.txt"), "secret\n").expect("secret");

    let archive = dir.path().join("ignore.archive");
    let built = build_archive(&source, &archive, |_| {}).expect("build");
    apply_archive(&archive, &projects, "work", "demo", &built, |_| {}).expect("apply");
    assert_eq!(
        std::fs::read_to_string(dest.join("keep.txt")).expect("keep"),
        "keep\n"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("important.log")).expect("negated"),
        "important\n"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("dir/keep.txt")).expect("nested keep"),
        "nested keep\n"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join(".git/HEAD")).expect("head"),
        "ref: refs/heads/main\n"
    );
    assert!(dest.join(".gitignore").is_file());
    assert!(dest.join("dir/.gitignore").is_file());
    assert!(dest.join("present/empty").is_dir());
    assert!(!dest.join("ignored.txt").exists());
    assert!(!dest.join("build").exists());
    assert!(!dest.join("debug.log").exists());
    assert!(!dest.join("dir/secret.txt").exists());

    let manifest = sa_core::transfer::build_manifest(&source, |_| {}).expect("manifest");
    let paths: Vec<String> = manifest
        .iter()
        .map(|entry| {
            let raw =
                base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &entry.path)
                    .expect("base64");
            String::from_utf8(raw).expect("utf8")
        })
        .collect();
    assert!(paths.contains(&"keep.txt".to_owned()), "{paths:?}");
    for ignored in [
        "ignored.txt",
        "build",
        "build/out.o",
        "debug.log",
        "dir/secret.txt",
    ] {
        assert!(
            !paths.iter().any(|path| path == ignored),
            "ignored entry {ignored} leaked into the manifest: {paths:?}"
        );
    }
}

#[test]
fn handback_preserves_local_ignored_files_without_syncing_them() {
    use sa_core::transfer::{build_manifest, prepare_staging};
    let dir = tempfile::tempdir().expect("tempdir");
    let local = dir.path().join("local");
    let remote = dir.path().join("remote");
    let staging = dir.path().join("staging");
    for root in [&local, &remote] {
        std::fs::create_dir_all(root.join("cache")).expect("cache");
        std::fs::write(root.join(".gitignore"), "cache/\nlocal.log\n").expect("ignore");
        std::fs::write(root.join("keep.txt"), "file\n").expect("keep");
    }
    std::fs::write(local.join("cache/artifact"), "local cache\n").expect("local cache");
    std::fs::write(local.join("local.log"), "local log\n").expect("local log");
    std::fs::write(remote.join("cache/remote-artifact"), "remote cache\n").expect("remote cache");
    std::fs::write(remote.join("local.log"), "remote log\n").expect("remote log");
    let local_manifest = build_manifest(&local, |_| {}).expect("local manifest");
    let remote_manifest = build_manifest(&remote, |_| {}).expect("remote manifest");
    let plan = prepare_staging(
        Some(&local),
        &local_manifest,
        &remote_manifest,
        &staging,
        |_| {},
    )
    .expect("prepare");
    assert_eq!(
        plan.needed.len(),
        0,
        "ignored files are not fetched: {plan:?}"
    );
    assert_eq!(
        std::fs::read_to_string(staging.join("cache/artifact")).expect("local cache preserved"),
        "local cache\n"
    );
    assert_eq!(
        std::fs::read_to_string(staging.join("local.log")).expect("local log preserved"),
        "local log\n"
    );
    assert!(!staging.join("cache/remote-artifact").exists());
}

/// one session in a project with a subdirectory working directory and a short log.
fn session_with_log(manager: &Arc<Manager>, cwd: &std::path::Path) -> String {
    let id = manager
        .create_session(cwd.to_str().expect("utf8"), None, "test")
        .expect("session")
        .session_id;
    manager
        .append(
            &id,
            sa_proto::session::kinds::TURN_STARTED,
            &serde_json::json!({"turn_id": "t1"}),
        )
        .expect("turn started");
    manager
        .append(
            &id,
            sa_proto::session::kinds::LLM_DELTA,
            &serde_json::json!({"text": "hi"}),
        )
        .expect("delta");
    manager
        .append(
            &id,
            sa_proto::session::kinds::TURN_COMPLETED,
            &serde_json::json!({"turn_id": "t1"}),
        )
        .expect("turn completed");
    id
}

#[test]
fn a_session_travels_to_the_daemon_that_takes_its_project() {
    use sa_proto::session::SessionState;

    let dir = tempfile::tempdir().expect("tempdir");
    let local = manager_at(dir.path());
    let remote_dir = tempfile::tempdir().expect("tempdir");
    let remote = manager_at(remote_dir.path());
    let local_project = local.projects_dir().join("work/demo");
    let local_cwd = local_project.join("sub");
    std::fs::create_dir_all(&local_cwd).expect("project");
    let remote_project = remote.projects_dir().join("work/demo");
    std::fs::create_dir_all(remote_project.join("sub")).expect("remote project");

    let id = session_with_log(&local, &local_cwd);
    let before = local
        .attach(&id, 0, 500)
        .expect("attach")
        .events
        .iter()
        .map(|event| {
            (
                event.seq,
                event.kind.clone(),
                event.at,
                event.payload.clone(),
            )
        })
        .collect::<Vec<_>>();

    let moved = local
        .export_project_sessions("work", "demo")
        .expect("export sessions");
    assert_eq!(moved.len(), 1, "one session in the project: {moved:?}");
    let first = moved.first().expect("one session in the project");
    assert_eq!(first.id, id);
    assert_eq!(
        first.cwd_rel, "sub",
        "the working directory travels relative to the project root"
    );
    assert!(
        remote
            .export_project_sessions("work", "demo")
            .expect("export sessions")
            .is_empty(),
        "a session belongs to one host at a time"
    );

    // the receiving side: row first, then the log in pages, then live.
    remote
        .transfer_session_begin("work", "demo", first)
        .expect("begin");
    let landing = remote
        .list_sessions()
        .expect("sessions")
        .into_iter()
        .find(|row| row.id == id)
        .expect("the received session is listed");
    assert_eq!(
        landing.state,
        SessionState::Relocating,
        "a half arrived log takes no turns"
    );
    assert_eq!(
        std::path::Path::new(&landing.cwd),
        remote_project.join("sub"),
        "the working directory is re-rooted on the receiving host"
    );
    let mut from_seq = 0;
    loop {
        let page = local
            .transfer_session_events(&id, from_seq, 2)
            .expect("page");
        if !page.events.is_empty() {
            remote
                .transfer_session_write(&id, &page.events)
                .expect("write");
        }
        if !page.more {
            break;
        }
        from_seq = page.next_seq;
    }
    remote
        .transfer_session_finish(&id, first.state)
        .expect("finish");

    let live = remote
        .list_sessions()
        .expect("sessions")
        .into_iter()
        .find(|row| row.id == id)
        .expect("listed");
    assert_eq!(live.state, SessionState::Active);
    let after = remote
        .attach(&id, 0, 500)
        .expect("attach")
        .events
        .iter()
        .map(|event| {
            (
                event.seq,
                event.kind.clone(),
                event.at,
                event.payload.clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(before, after, "the log arrives seq for seq, unchanged");

    // the source keeps the row only as a marker: read-only, and no turn of its own.
    local
        .relocate_sessions(std::slice::from_ref(&id))
        .expect("relocate");
    let left = local
        .list_sessions()
        .expect("sessions")
        .into_iter()
        .find(|row| row.id == id)
        .expect("still listed locally");
    assert_eq!(left.state, SessionState::Relocated);
    assert!(
        local
            .start_turn(&sa_core::manager::NewTurn::new(&id, "hello"))
            .is_err(),
        "a relocated session takes no turn on the host it left"
    );
}

#[test]
fn a_move_that_fails_leaves_no_half_arrived_session_behind() {
    use sa_proto::session::SessionState;

    let dir = tempfile::tempdir().expect("tempdir");
    let local = manager_at(dir.path());
    let remote_dir = tempfile::tempdir().expect("tempdir");
    let remote = manager_at(remote_dir.path());
    let local_cwd = local.projects_dir().join("work/demo");
    std::fs::create_dir_all(&local_cwd).expect("project");
    std::fs::create_dir_all(remote.projects_dir().join("work/demo")).expect("remote project");
    let id = session_with_log(&local, &local_cwd);
    let moved = local
        .export_project_sessions("work", "demo")
        .expect("export sessions");
    remote
        .transfer_session_begin(
            "work",
            "demo",
            moved.first().expect("one session in the project"),
        )
        .expect("begin");

    // the transfer errors out: the receiving side drops what it staged.
    remote
        .transfer_abort_project("work", "demo")
        .expect("abort");
    let left: Vec<_> = remote
        .list_sessions()
        .expect("sessions")
        .into_iter()
        .filter(|row| row.id == id)
        .collect();
    assert!(
        left.is_empty(),
        "an aborted move leaves no session staged: {left:?}"
    );
    assert_eq!(
        remote
            .list_sessions_including_deleted()
            .expect("sessions")
            .into_iter()
            .find(|row| row.id == id)
            .map(|row| row.state),
        Some(SessionState::Deleted)
    );

    // and the source session is untouched: it still takes its turns.
    let still = local
        .list_sessions()
        .expect("sessions")
        .into_iter()
        .find(|row| row.id == id)
        .expect("listed");
    assert_eq!(still.state, SessionState::Active);
}
