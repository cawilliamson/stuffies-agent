//! managed signing and push keys: validation, scoping, git environment and the wire.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use sa_core::dispatcher::{ConnState, Dispatcher};
use sa_core::keys::{KeyEntry, KeyKind, KeyStore};
use sa_core::llm::Provider;
use sa_core::manager::{Manager, ManagerConfig};
use sa_core::store::Store;
use sa_proto::rpc::{Id, Request};
use serde_json::{json, Value};

fn ssh_key(dir: &Path) -> String {
    let path = dir.join(format!("ssh-{}", uuid::Uuid::new_v4()));
    let status = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&path)
        .status()
        .expect("ssh-keygen");
    assert!(status.success(), "ssh-keygen failed");
    std::fs::read_to_string(&path).expect("ssh private key")
}

fn gpg_key(dir: &Path) -> String {
    let home = dir.join(format!("gpg-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).expect("gpg home");
    let generated = Command::new("gpg")
        .arg("--homedir")
        .arg(&home)
        .args([
            "--batch",
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--quick-generate-key",
            "SA Test <sa-test@example.com>",
            "ed25519",
            "cert,sign",
            "1y",
        ])
        .output()
        .expect("gpg generate");
    assert!(
        generated.status.success(),
        "gpg generate: {}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let exported = Command::new("gpg")
        .arg("--homedir")
        .arg(&home)
        .args(["--batch", "--armor", "--export-secret-keys"])
        .output()
        .expect("gpg export");
    assert!(
        exported.status.success(),
        "gpg export: {}",
        String::from_utf8_lossy(&exported.stderr)
    );
    String::from_utf8(exported.stdout).expect("armored key")
}

fn entry(name: &str, kind: KeyKind, scope: &str, private_key: &str) -> KeyEntry {
    let mut entry = KeyEntry::default();
    entry.name = name.to_owned();
    entry.kind = kind;
    entry.scope = scope.to_owned();
    entry.private_key = private_key.to_owned();
    entry
}

fn env_map(env: &[(String, String)]) -> HashMap<String, String> {
    env.iter().cloned().collect()
}

#[test]
fn keys_are_validated_stored_and_scoped() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store =
        KeyStore::open(dir.path().join("keys.json"), dir.path().join("run/keys")).expect("open");
    let private = ssh_key(dir.path());
    let added = store
        .add(entry("global-ssh", KeyKind::Ssh, "global", &private))
        .expect("add");
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].name, "global-ssh");
    assert!(added[0].fingerprint.starts_with("SHA256:"), "{added:?}");
    let json = serde_json::to_string(&added).expect("json");
    assert!(!json.contains("PRIVATE KEY"), "{json}");

    let mode = std::fs::metadata(dir.path().join("keys.json"))
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "the key store is private");

    let exported = store.export().expect("export");
    assert_eq!(exported.len(), 1);
    assert_eq!(exported[0].private_key, private);

    // changing scope without retyping the key keeps the stored material and fingerprint.
    let updated = store
        .add(entry("global-ssh", KeyKind::Ssh, "group:work", ""))
        .expect("update");
    assert_eq!(updated[0].scope, "group:work");
    assert_eq!(updated[0].fingerprint, added[0].fingerprint);

    let bad_scope = store
        .add(entry("bad", KeyKind::Ssh, "team:work", &private))
        .expect_err("bad scope refused");
    assert!(bad_scope.to_string().contains("scope"), "{bad_scope}");
    let bad_key = store
        .add(entry(
            "bad-key",
            KeyKind::Ssh,
            "global",
            "not a private key",
        ))
        .expect_err("bad key refused");
    assert!(
        bad_key.to_string().contains("ssh key rejected"),
        "{bad_key}"
    );

    let synced = store
        .sync(vec![
            entry("one", KeyKind::Ssh, "global", &private),
            entry("two", KeyKind::Ssh, "project:work/demo", &private),
        ])
        .expect("sync");
    assert_eq!(
        synced
            .iter()
            .map(|key| key.name.as_str())
            .collect::<Vec<_>>(),
        ["one", "two"]
    );
    let deleted = store.delete("one").expect("delete");
    assert_eq!(deleted.len(), 1);
    assert_eq!(store.list().expect("list").len(), 1);
}

#[test]
fn keys_flow_from_project_to_group_to_global_for_git() {
    let dir = tempfile::tempdir().expect("tempdir");
    let projects = dir.path().join("projects");
    let project = projects.join("work/demo");
    std::fs::create_dir_all(&project).expect("project dirs");
    let other = projects.join("work/other");
    std::fs::create_dir_all(&other).expect("other dirs");
    let store =
        KeyStore::open(dir.path().join("keys.json"), dir.path().join("run/keys")).expect("open");
    let global = ssh_key(dir.path());
    let group = ssh_key(dir.path());
    let project_key = ssh_key(dir.path());
    store
        .add(entry("global", KeyKind::Ssh, "global", &global))
        .expect("global");
    store
        .add(entry("group", KeyKind::Ssh, "group:work", &group))
        .expect("group");
    store
        .add(entry(
            "project",
            KeyKind::Ssh,
            "project:work/demo",
            &project_key,
        ))
        .expect("project");

    let env = env_map(&store.git_env(&project, &projects).expect("git env"));
    let command = env.get("GIT_SSH_COMMAND").expect("ssh command");
    assert!(command.contains("IdentitiesOnly=yes"), "{command}");
    assert!(command.contains("IdentityAgent=none"), "{command}");
    assert!(command.matches("-i ").count() == 3, "{command}");
    assert_eq!(env.get("GIT_CONFIG_COUNT"), Some(&"4".to_owned()));
    assert_eq!(
        env.get("GIT_CONFIG_KEY_0").map(String::as_str),
        Some("gpg.format")
    );
    assert_eq!(
        env.get("GIT_CONFIG_VALUE_0").map(String::as_str),
        Some("ssh")
    );
    let signing = env.get("GIT_CONFIG_VALUE_3").expect("signing key").clone();
    assert!(signing.contains("ssh-project"), "{signing}");
    let key_files: Vec<String> = std::fs::read_dir(dir.path().join("run/keys"))
        .expect("keys dir")
        .flatten()
        .map(|entry| entry.path().join("id").display().to_string())
        .collect();
    assert!(
        key_files.iter().any(|file| file == &signing),
        "{signing} {key_files:?}"
    );
    let first_key = signing;
    assert_eq!(
        std::fs::metadata(&first_key)
            .expect("key metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let key_dir = std::path::Path::new(&first_key).parent().expect("key dir");
    assert_eq!(
        std::fs::metadata(key_dir)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let other_env = env_map(&store.git_env(&other, &projects).expect("other env"));
    let other_command = other_env.get("GIT_SSH_COMMAND").expect("ssh command");
    assert!(other_command.matches("-i ").count() == 2, "{other_command}");
    assert!(other_command.contains("ssh-global"), "{other_command}");
    assert!(other_command.contains("ssh-group"), "{other_command}");
    assert!(!other_command.contains("ssh-project"), "{other_command}");
}

#[test]
fn managed_gpg_key_signs_a_commit_without_a_prompt() {
    let dir = tempfile::tempdir().expect("tempdir");
    let projects = dir.path().join("projects");
    let project = projects.join("work/demo");
    std::fs::create_dir_all(&project).expect("project dirs");
    let store =
        KeyStore::open(dir.path().join("keys.json"), dir.path().join("run/keys")).expect("open");
    let key = gpg_key(dir.path());
    let added = store
        .add(entry("work-gpg", KeyKind::Gpg, "group:work", &key))
        .expect("gpg add");
    assert_eq!(added[0].fingerprint.len(), 40);

    Command::new("git")
        .args(["init", "-q"])
        .current_dir(&project)
        .status()
        .expect("git init");
    let env = store.git_env(&project, &projects).expect("git env");
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "signed",
        ])
        .current_dir(&project)
        .envs(env)
        .output()
        .expect("git commit");
    assert!(
        output.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let commit = Command::new("git")
        .args(["cat-file", "commit", "HEAD"])
        .current_dir(&project)
        .output()
        .expect("cat commit");
    let body = String::from_utf8_lossy(&commit.stdout);
    assert!(body.contains("gpgsig"), "commit was not signed: {body}");
}

#[test]
fn managed_ssh_key_signs_and_authorises_commits() {
    let dir = tempfile::tempdir().expect("tempdir");
    let projects = dir.path().join("projects");
    let project = projects.join("work/demo");
    std::fs::create_dir_all(&project).expect("project dirs");
    let store =
        KeyStore::open(dir.path().join("keys.json"), dir.path().join("run/keys")).expect("open");
    let key = ssh_key(dir.path());
    store
        .add(entry("work-ssh", KeyKind::Ssh, "project:work/demo", &key))
        .expect("ssh add");
    Command::new("git")
        .args(["init", "-q"])
        .current_dir(&project)
        .status()
        .expect("git init");
    let env = store.git_env(&project, &projects).expect("git env");
    let output = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--allow-empty",
            "-m",
            "signed",
        ])
        .current_dir(&project)
        .envs(env)
        .output()
        .expect("git commit");
    assert!(
        output.status.success(),
        "git commit failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let commit = Command::new("git")
        .args(["cat-file", "commit", "HEAD"])
        .current_dir(&project)
        .output()
        .expect("cat commit");
    let body = String::from_utf8_lossy(&commit.stdout);
    assert!(
        body.contains("SSH SIGNATURE"),
        "commit was not signed: {body}"
    );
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

#[test]
fn the_key_wire_manages_and_exports_keys() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(
        KeyStore::open(dir.path().join("keys.json"), dir.path().join("run/keys")).expect("open"),
    );
    let private = ssh_key(dir.path());
    let store_handle = std::sync::Arc::clone(&store);
    let manager = Arc::new(Manager::new(
        Store::open(&dir.path().join("sa.db")).expect("store"),
        Arc::new(
            ManagerConfig::new(
                "test-host".to_owned(),
                Arc::new(sa_core::test_model::ScriptedProvider::new(Vec::new()))
                    as Arc<dyn Provider>,
            )
            .with_keys(store_handle)
            .with_projects_dir(dir.path().join("projects")),
        ),
    ));
    let dispatcher = Dispatcher::new(manager);
    let mut conn = ConnState::new(1);
    let hello = call(
        &dispatcher,
        &mut conn,
        1,
        "hello",
        json!({"protocol": 1, "client": "spec", "client_version": "0"}),
    );
    assert!(hello["error"].is_null(), "{hello}");
    let listed = call(&dispatcher, &mut conn, 2, "key.list", json!({}));
    assert_eq!(listed["result"]["keys"], json!([]));
    let added = call(
        &dispatcher,
        &mut conn,
        3,
        "key.add",
        json!({
            "name": "global-ssh",
            "kind": "ssh",
            "scope": "global",
            "private_key": private,
        }),
    );
    assert!(added["error"].is_null(), "{added}");
    assert_eq!(added["result"]["keys"][0]["name"], "global-ssh");
    assert!(
        !added.to_string().contains("PRIVATE KEY"),
        "key.list/summary never leaks private material: {added}"
    );
    let exported = call(&dispatcher, &mut conn, 4, "key.export", json!({}));
    assert!(exported["result"]["keys"][0]["private_key"]
        .as_str()
        .is_some_and(|key| key.contains("PRIVATE KEY")));
    let synced = call(
        &dispatcher,
        &mut conn,
        5,
        "key.sync",
        json!({"keys": exported["result"]["keys"].clone()}),
    );
    assert!(synced["error"].is_null(), "{synced}");
    let deleted = call(
        &dispatcher,
        &mut conn,
        6,
        "key.delete",
        json!({"name": "global-ssh"}),
    );
    assert_eq!(deleted["result"]["keys"], json!([]));
}
