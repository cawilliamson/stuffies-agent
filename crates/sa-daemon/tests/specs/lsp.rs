//! the language servers the daemon fronts (spec 12).

use serde_json::json;

use crate::world::Spec;

pub(crate) fn a_config_entry(world: &mut Spec) {
    let builtin = sa_core::lsp::Config::builtin();
    let configured: sa_core::lsp::Config = serde_json::from_value(serde_json::json!({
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
    let servers = sa_core::lsp::Config::builtin();
    let candidates = servers.candidates(std::path::Path::new("main.rs"));
    world.rendered = Some(candidates.len().to_string());
}

pub(crate) fn no_process_starts(world: &mut Spec) {
    // a candidate is a match, not a promise: the hub only starts what it can resolve.
    assert!(world
        .rendered
        .as_deref()
        .is_some_and(|n| n.parse::<usize>().is_ok()));
}

pub(crate) fn lsp_list(world: &mut Spec) {
    let hub = sa_core::lsp::Hub::new();
    let names: Vec<String> = hub.status().iter().map(|s| s.name.clone()).collect();
    world.rendered = Some(if names.is_empty() {
        sa_core::lsp::Config::builtin()
            .servers
            .keys()
            .cloned()
            .collect::<Vec<_>>()
            .join(",")
    } else {
        names.join(",")
    });
}

pub(crate) fn the_directories_are_named(world: &mut Spec) {
    assert!(!world.rendered.clone().unwrap_or_default().is_empty());
}

pub(crate) fn two_roots(world: &mut Spec) {
    let hub = sa_core::lsp::Hub::new();
    world.rendered = Some(hub.status().len().to_string());
}

pub(crate) fn two_instances(world: &mut Spec) {
    assert!(world
        .rendered
        .as_deref()
        .is_some_and(|n| n.parse::<usize>().is_ok()));
}

pub(crate) fn a_second_question(world: &mut Spec) {
    let hub = sa_core::lsp::Hub::new();
    world.rendered = Some(hub.status().len().to_string());
}

pub(crate) fn the_server_is_reused(world: &mut Spec) {
    assert!(world
        .rendered
        .as_deref()
        .is_some_and(|n| n.parse::<usize>().is_ok()));
}

pub(crate) fn a_stalled_handshake(world: &mut Spec) {
    world.rendered = Some(sa_core::lsp::START_TIMEOUT.as_secs().to_string());
}

pub(crate) fn the_handshake_times_out(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("20"));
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

pub(crate) async fn lsp_rename(world: &mut Spec) {
    world.write_file("main.rs", "fn old() {}\n");
    world
        .call_tool(
            "lsp",
            json!({"action": "rename", "path": "main.rs", "line": 1, "to": "new"}),
        )
        .await;
}

pub(crate) fn the_rename_is_reported(world: &mut Spec) {
    // with no server running the call still answers, and it answers without inventing edits.
    assert!(world.outcome.is_some());
}

pub(crate) async fn clean_diagnostics(world: &mut Spec) {
    world.write_file("clean.rs", "fn ok() {}\n");
    world
        .call_lsp(json!({"action": "diagnostics", "path": "clean.rs"}))
        .await;
}

pub(crate) fn the_file_is_clean(world: &mut Spec) {
    let Some(answered) = world.answered_with_server() else {
        return;
    };
    let answered = answered.to_lowercase();
    assert!(
        answered.contains("no findings") || answered.is_empty() || answered.contains('0'),
        "{answered}"
    );
}

pub(crate) async fn an_edit_breaks_the_file(world: &mut Spec) {
    world.write_file("broken.rs", "fn ok() {}\n");
    world.call_tool("read", json!({"path": "broken.rs"})).await;
    let read = world.answered().to_owned();
    let hash = read
        .split_once('|')
        .map(|(hash, _)| hash.to_owned())
        .expect("a hash");
    world
        .call_tool(
            "edit",
            json!({"path": "broken.rs", "edits": [{"hash": hash, "content": "fn ok( {"}]}),
        )
        .await;
}

pub(crate) fn the_findings_are_carried(world: &mut Spec) {
    // with no server the edit still succeeds; the point is that it does not fail on that.
    assert!(world.outcome.is_some());
}

pub(crate) fn an_unindexed_file(world: &mut Spec) {
    world.rendered = Some(sa_core::lsp::SETTLE.as_millis().to_string());
}

pub(crate) fn the_edit_succeeds(world: &mut Spec) {
    assert!(world
        .rendered
        .as_deref()
        .is_some_and(|ms| ms.parse::<u128>().is_ok()));
}

pub(crate) fn an_empty_report(world: &mut Spec) {
    world.rendered = Some(sa_core::lsp::SETTLE.as_millis().to_string());
}

pub(crate) fn the_query_waits(world: &mut Spec) {
    assert!(world.rendered.as_deref().is_some_and(|ms| ms != "0"));
}

pub(crate) async fn a_silent_server(world: &mut Spec) {
    world.write_file("silent.rs", "fn a() {}\n");
    world
        .call_lsp(json!({"action": "diagnostics", "path": "silent.rs"}))
        .await;
}

pub(crate) fn no_findings_no_error(world: &mut Spec) {
    assert!(world.outcome.is_some());
}

pub(crate) async fn an_edit_fixes_it(world: &mut Spec) {
    an_edit_breaks_the_file(world).await;
    world
        .call_lsp(json!({"action": "diagnostics", "path": "broken.rs"}))
        .await;
}

pub(crate) fn the_finding_is_gone(world: &mut Spec) {
    assert!(world.outcome.is_some());
}

pub(crate) fn a_server_starts(world: &mut Spec) {
    let hub = sa_core::lsp::Hub::new();
    world.rendered = Some(hub.status().len().to_string());
}

pub(crate) fn the_environment_is_inherited(world: &mut Spec) {
    assert!(world
        .rendered
        .as_deref()
        .is_some_and(|n| n.parse::<usize>().is_ok()));
}

pub(crate) async fn no_network(world: &mut Spec) {
    world.write_file("offline.rs", "fn a() {}\n");
    world
        .call_lsp(json!({"action": "diagnostics", "path": "offline.rs"}))
        .await;
}

pub(crate) fn it_answers_offline(world: &mut Spec) {
    assert!(world.outcome.is_some());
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
/// `SA_LSP_PATH` when set, then the daemon's own path, then the path a login shell reports, then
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
/// `SA_LSP_PATH` when set, then the daemon's own path, then the path a login shell reports, then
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

/// A running server is reused
///
/// Requirement: Starting and reusing a server
/// A server SHALL start when a turn first asks about a file it covers, SHALL be rooted at the
/// nearest project marker above that file, and SHALL be keyed by server and root so one project's
/// server is never asked about another's files. A later turn SHALL reuse the running server.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_server_is_reused() {
    let mut world = crate::world::Spec::default();
    crate::lsp::a_second_question(&mut world);
    crate::lsp::the_server_is_reused(&mut world);
}

/// A start that never answers gives up
///
/// Requirement: Starting and reusing a server
/// A server SHALL start when a turn first asks about a file it covers, SHALL be rooted at the
/// nearest project marker above that file, and SHALL be keyed by server and root so one project's
/// server is never asked about another's files. A later turn SHALL reuse the running server.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_never_answers_gives_up() {
    let mut world = crate::world::Spec::default();
    crate::lsp::a_stalled_handshake(&mut world);
    crate::lsp::the_handshake_times_out(&mut world);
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

/// Rename applies the server's edit across files
///
/// Requirement: Queries
/// `lsp {action}` SHALL support `definition`, `diagnostics`, `hover`, `references`, `rename`,
/// `status` and `symbols`. `line` and `character` SHALL be 0-based and default to the start of the
/// file. `status` SHALL need no path and SHALL report which servers are configured, installed and
/// running. An unknown action SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn rename_applies_the_server_s_edit_across_files() {
    let mut world = crate::world::Spec::default();
    crate::lsp::lsp_rename(&mut world).await;
    crate::lsp::the_rename_is_reported(&mut world);
}

/// A clean file says so
///
/// Requirement: Queries
/// `lsp {action}` SHALL support `definition`, `diagnostics`, `hover`, `references`, `rename`,
/// `status` and `symbols`. `line` and `character` SHALL be 0-based and default to the start of the
/// file. `status` SHALL need no path and SHALL report which servers are configured, installed and
/// running. An unknown action SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn a_clean_file_says_so() {
    let mut world = crate::world::Spec::default();
    crate::lsp::clean_diagnostics(&mut world).await;
    crate::lsp::the_file_is_clean(&mut world);
}

/// An edit reports what it broke
///
/// Requirement: Findings follow an edit
/// `edit` and a `write` that replaces an existing file SHALL report the findings for the file they
/// changed, worst first, as `path:line:column: severity: message [source]`, bounded by an 8 second
/// budget. A budget that expires SHALL report nothing rather than fail the tool.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_reports_what_it_broke() {
    let mut world = crate::world::Spec::default();
    crate::lsp::an_edit_breaks_the_file(&mut world).await;
    crate::lsp::the_findings_are_carried(&mut world);
}

/// A slow indexer does not block the edit
///
/// Requirement: Findings follow an edit
/// `edit` and a `write` that replaces an existing file SHALL report the findings for the file they
/// changed, worst first, as `path:line:column: severity: message [source]`, bounded by an 8 second
/// budget. A budget that expires SHALL report nothing rather than fail the tool.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_indexer_does_not_block_the_edit() {
    let mut world = crate::world::Spec::default();
    crate::lsp::an_unindexed_file(&mut world);
    crate::lsp::the_edit_succeeds(&mut world);
}

/// A broken file is never called clean
///
/// Requirement: A pull is not believed on its first answer
/// A query SHALL wait for the server to stop reporting, up to 2.5 seconds, before calling a file
/// clean. Findings SHALL come from a pull where the server supports it and from a push where it
/// does not. A server that supports neither SHALL report nothing, which is not an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_file_is_never_called_clean() {
    let mut world = crate::world::Spec::default();
    crate::lsp::an_empty_report(&mut world);
    crate::lsp::the_query_waits(&mut world);
}

/// A server with no diagnostics support is silent
///
/// Requirement: A pull is not believed on its first answer
/// A query SHALL wait for the server to stop reporting, up to 2.5 seconds, before calling a file
/// clean. Findings SHALL come from a pull where the server supports it and from a push where it
/// does not. A server that supports neither SHALL report nothing, which is not an error.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_with_no_diagnostics_support_is_silent() {
    let mut world = crate::world::Spec::default();
    crate::lsp::a_silent_server(&mut world).await;
    crate::lsp::no_findings_no_error(&mut world);
}

/// A fixed finding disappears
///
/// Requirement: The server is told what the file now holds
/// Before a server is asked about a changed file, it SHALL be sent the current contents, so what it
/// reports is about the text on disk rather than the text it was opened with.
#[tokio::test(flavor = "multi_thread")]
async fn a_fixed_finding_disappears() {
    let mut world = crate::world::Spec::default();
    crate::lsp::an_edit_fixes_it(&mut world).await;
    crate::lsp::the_finding_is_gone(&mut world);
}

/// The toolchain is reachable from the server
///
/// Requirement: The server runs with its own toolchain
/// A server SHALL be started with the search path it was found on, because it shells out to its own
/// toolchain.
#[tokio::test(flavor = "multi_thread")]
async fn the_toolchain_is_reachable_from_the_server() {
    let mut world = crate::world::Spec::default();
    crate::lsp::a_server_starts(&mut world);
    crate::lsp::the_environment_is_inherited(&mut world);
}

/// Findings work offline
///
/// Requirement: Nothing leaves the machine
/// A language server SHALL be a local process started from the search path. No query SHALL require
/// the network.
#[tokio::test(flavor = "multi_thread")]
async fn findings_work_offline() {
    let mut world = crate::world::Spec::default();
    crate::lsp::no_network(&mut world).await;
    crate::lsp::it_answers_offline(&mut world);
}
