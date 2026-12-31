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
    let err = manager
        .create_session(source.to_str().expect("utf8"), None, "test")
        .expect_err("locked project refuses sessions");
    assert!(err.to_string().contains("locked"), "{err}");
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
