//! the language servers the daemon fronts.
//!
//! the behaviour that needs a real server is tested where a real server can be reached:
//! `crates/sa-core/tests/lsp.rs` and the unit tests in `sa-core/src/lsp.rs`.

use std::path::Path;

use serde_json::json;

use crate::world::Spec;

pub(crate) fn a_config_entry(world: &mut Spec) {
    let builtin = sa_core::lsp::Config::builtin();
    let configured: sa_core::lsp::Config = serde_json::from_value(json!({
        "servers": {"rust-analyzer": {"command": "/custom/ra", "args": ["--flag"]}}
    }))
    .expect("config");
    let merged = sa_core::lsp::Config::merged(builtin, configured);
    let entry = merged.servers.get("rust-analyzer").expect("the entry");
    world.rendered = Some(format!(
        "{}:{}:{}",
        entry.command,
        entry.args.join(" "),
        entry.file_types.join(",")
    ));
}

pub(crate) fn the_entry_is_merged(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    let mut parts = rendered.split(':');
    assert_eq!(parts.next(), Some("/custom/ra"), "{rendered}");
    assert_eq!(parts.next(), Some("--flag"), "{rendered}");
    let types = parts.next().unwrap_or_default();
    assert!(
        types.contains(".rs"),
        "the file types were dropped: {rendered}"
    );
}

pub(crate) fn no_config(world: &mut Spec) {
    let servers = sa_core::lsp::Config::builtin();
    world.rendered = Some(
        servers
            .servers
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(","),
    );
}

pub(crate) fn the_builtins_are_used(world: &mut Spec) {
    assert!(
        world
            .rendered
            .as_deref()
            .is_some_and(|names| !names.is_empty()),
        "the built-in servers vanished"
    );
}

pub(crate) fn a_missing_server_binary(world: &mut Spec) {
    let config: sa_core::lsp::Config = serde_json::from_value(json!({
        "servers": {"ghost": {"command": "/definitely/not/a/language-server", "fileTypes": [".rs"]}}
    }))
    .expect("config");
    world.rendered = config
        .select(Path::new("main.rs"))
        .map(|(name, _)| name.to_owned());
}

pub(crate) fn no_process_starts(world: &mut Spec) {
    assert_eq!(
        world.rendered.as_deref(),
        None,
        "an uninstalled server was chosen"
    );
    let hub = sa_core::lsp::Hub::new();
    assert!(
        hub.status().iter().all(|server| !server.running),
        "a server is running without having been asked"
    );
}

pub(crate) fn lsp_list(world: &mut Spec) {
    world.rpc("lsp.list", json!({}));
}

pub(crate) fn the_directories_are_named(world: &mut Spec) {
    let result = world.result();
    let path: Vec<&str> = result["search_path"]
        .as_array()
        .map(|paths| paths.iter().filter_map(|path| path.as_str()).collect())
        .unwrap_or_default();
    assert!(
        !path.is_empty(),
        "the search path was not reported: {result}"
    );
    for dir in &path {
        assert!(
            std::path::Path::new(dir).is_absolute(),
            "a relative directory was reported: {dir}"
        );
    }
    // the last fallback is the user's own bin directory, so a server installed there is found.
    let home = std::env::var("HOME").unwrap_or_default();
    if !home.is_empty() {
        let expected = format!("{home}/.local/bin");
        assert!(
            path.iter().any(|dir| *dir == expected),
            "{expected} is not searched: {result}"
        );
    }
}

pub(crate) fn two_roots(world: &mut Spec) {
    world.write_file("a/Cargo.toml", "[package]\nname = \"a\"\n");
    world.write_file("b/Cargo.toml", "[package]\nname = \"b\"\n");
    world.write_file("a/src/lib.rs", "fn a() {}\n");
    world.write_file("b/src/lib.rs", "fn b() {}\n");
    let root = world.root();
    let markers = vec!["Cargo.toml".to_owned()];
    let one = sa_core::lsp::root_for(&root.join("a/src/lib.rs"), &markers, &root);
    let two = sa_core::lsp::root_for(&root.join("b/src/lib.rs"), &markers, &root);
    world.rendered = Some(format!("{}|{}", one.display(), two.display()));
}

pub(crate) fn two_instances(world: &mut Spec) {
    let rendered = world.rendered.clone().unwrap_or_default();
    let (one, two) = rendered.split_once('|').expect("one|two");
    assert_ne!(
        one, two,
        "two projects resolved to the same server root: {rendered}"
    );
    assert!(
        one.ends_with("/a"),
        "the nearest marker was not used: {one}"
    );
    assert!(
        two.ends_with("/b"),
        "the nearest marker was not used: {two}"
    );
}

pub(crate) fn lsp_status(world: &mut Spec) {
    world.rpc("lsp.list", json!({}));
}

pub(crate) fn the_status_is_complete(world: &mut Spec) {
    let listed = world.result();
    let row = listed["servers"]
        .as_array()
        .and_then(|rows| rows.first())
        .cloned()
        .expect("a server");
    for field in ["name", "installed", "running"] {
        assert!(row.get(field).is_some(), "{field} is missing: {row}");
    }
}

pub(crate) async fn clean_diagnostics(world: &mut Spec) {
    world.write_file("clean.rs", "fn ok() {}\n");
    world
        .call_lsp(json!({"action": "diagnostics", "path": "clean.rs"}))
        .await;
}

pub(crate) fn the_file_is_clean(world: &mut Spec) {
    let answered = world.answered().to_lowercase();
    assert!(
        answered.contains("no findings") || answered.is_empty() || answered.contains('0'),
        "{answered}"
    );
}

// ---- the scenarios, as tests ----

/// A configured entry overrides the built-in one
///
/// Requirement: Server table
/// The server table SHALL be read from `$XDG_CONFIG_HOME/stuffies-agent/lsp.json` in the shape `oh-
/// my-pi` ships in `defaults.json` — `fileTypes`, `rootMarkers`, `initOptions`, `settings` and
/// `isLinter` — merged over the built-in entries, so an entry of the same name corrects a command
/// or argument without restating the file types.
#[tokio::test(flavor = "multi_thread")]
async fn a_configured_entry_overrides_the_built_in_one() {
    let mut world = crate::world::Spec::default();
    crate::lsp::a_config_entry(&mut world);
    crate::lsp::the_entry_is_merged(&mut world);
}

/// An absent config leaves the built-ins
///
/// Requirement: Server table
/// The server table SHALL be read from `$XDG_CONFIG_HOME/stuffies-agent/lsp.json` in the shape `oh-
/// my-pi` ships in `defaults.json` — `fileTypes`, `rootMarkers`, `initOptions`, `settings` and
/// `isLinter` — merged over the built-in entries, so an entry of the same name corrects a command
/// or argument without restating the file types.
#[tokio::test(flavor = "multi_thread")]
async fn an_absent_config_leaves_the_built_ins() {
    let mut world = crate::world::Spec::default();
    crate::lsp::no_config(&mut world);
    crate::lsp::the_builtins_are_used(&mut world);
}

/// An uninstalled server is never started
///
/// Requirement: A server must be installed to be chosen
/// A server SHALL be chosen only when its binary is found on the search path, which is
/// `lsp.search_path` when set, then the daemon's own path, then the path a login shell reports, then
/// `~/.local/bin`. No distribution's directories SHALL be named in the code.
#[tokio::test(flavor = "multi_thread")]
async fn an_uninstalled_server_is_never_started() {
    let mut world = crate::world::Spec::default();
    crate::lsp::a_missing_server_binary(&mut world);
    crate::lsp::no_process_starts(&mut world);
}

/// The search path is reported
///
/// Requirement: A server must be installed to be chosen
/// A server SHALL be chosen only when its binary is found on the search path, which is
/// `lsp.search_path` when set, then the daemon's own path, then the path a login shell reports, then
/// `~/.local/bin`. No distribution's directories SHALL be named in the code.
#[tokio::test(flavor = "multi_thread")]
async fn the_search_path_is_reported() {
    let mut world = crate::world::Spec::default();
    crate::lsp::lsp_list(&mut world);
    crate::lsp::the_directories_are_named(&mut world);
}

/// One project's server is not asked about another's files
///
/// Requirement: Starting and reusing a server
/// A server SHALL start when a turn first asks about a file it covers, SHALL be rooted at the
/// nearest project marker above that file, and SHALL be keyed by server and root so one project's
/// server is never asked about another's files. A later turn SHALL reuse the running server.
#[tokio::test(flavor = "multi_thread")]
async fn one_project_s_server_is_not_asked_about_another_s_files() {
    let mut world = crate::world::Spec::default();
    crate::lsp::two_roots(&mut world);
    crate::lsp::two_instances(&mut world);
}

/// Status needs no path
///
/// Requirement: Queries
/// `lsp {action}` SHALL support `definition`, `diagnostics`, `hover`, `references`, `rename`,
/// `status` and `symbols`. `line` and `character` SHALL be 0-based and default to the start of the
/// file. `status` SHALL need no path and SHALL report which servers are configured, installed and
/// running. An unknown action SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn status_needs_no_path() {
    let mut world = crate::world::Spec::default();
    crate::lsp::lsp_status(&mut world);
    crate::lsp::the_status_is_complete(&mut world);
}

/// A clean file says so
///
/// Requirement: Queries
/// `lsp {action}` SHALL support `definition`, `diagnostics`, `hover`, `references`, `rename`,
/// `status` and `symbols`. `line` and `character` SHALL be 0-based and default to the start of the
/// file. `status` SHALL need no path and SHALL report which servers are configured, installed and
/// running. An unknown action SHALL be an argument error.
///
/// ignored rather than passed when the machine has no language server installed: a scenario
/// that steps aside silently is a scenario that never tested anything.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a language server on the search path"]
async fn a_clean_file_says_so() {
    let mut world = crate::world::Spec::default();
    crate::lsp::clean_diagnostics(&mut world).await;
    crate::lsp::the_file_is_clean(&mut world);
}
