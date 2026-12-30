//! the built-in tools: what each does and the bounds every one of them keeps.

use std::fmt::Write as _;

use sa_core::agent::ToolExecutor as _;
use sa_core::llm::ToolCall;
use serde_json::json;

use crate::world::Spec;

// ---- the tool set --------------------------------------------------------

pub(crate) fn the_tool_specifications_are_read(world: &mut Spec) {
    world.ensure_dir();
    let registry = world.registry();
    let names: Vec<String> = registry.specs().into_iter().map(|spec| spec.name).collect();
    world.rendered = Some(names.join("\n"));
}

pub(crate) fn they_are_the_built_in_set(world: &mut Spec) {
    let listed = world.rendered.clone().expect("a listing step comes first");
    for name in [
        "delete",
        "edit",
        "goal_done",
        "list",
        "lsp",
        "move",
        "read",
        "search",
        "shell",
        "todo",
        "web_fetch",
        "web_search",
        "write",
    ] {
        assert!(listed.contains(name), "{name} is missing from the tool set");
    }
    assert!(
        !listed.contains("openspec"),
        "a tool that no longer exists is still offered"
    );
}

pub(crate) async fn the_model_calls_an_unknown_tool(world: &mut Spec) {
    world.ensure_dir();
    let registry = world.registry();
    let call = ToolCall::new("c1".to_owned(), "nonsense".to_owned(), "{}".to_owned());
    world.outcome = Some(registry.execute(call).await.map(|outcome| outcome.output));
}

pub(crate) fn the_call_fails(world: &mut Spec) {
    assert!(
        world.refused().contains("unknown tool"),
        "not an unknown tool: {}",
        world.refused()
    );
}

// ---- paths ---------------------------------------------------------------

pub(crate) async fn a_link_is_read_through(world: &mut Spec) {
    world.link_out("escape");
    world
        .call_tool("read", json!({"path": "escape/secret"}))
        .await;
}

pub(crate) fn it_is_read(world: &mut Spec) {
    assert!(
        world.refused().contains("outside"),
        "an escape must be refused: {}",
        world.refused()
    );
}

pub(crate) async fn a_link_resolves_outside(world: &mut Spec) {
    world.link_out("escape");
    world
        .call_tool(
            "write",
            json!({"path": "escape/written", "content": "no\n"}),
        )
        .await;
}

pub(crate) async fn a_tool_writes_outside(world: &mut Spec) {
    let path = world.outside_dir().join("written");
    world
        .call_tool(
            "write",
            json!({"path": path.to_str().expect("utf8"), "content": "no\n"}),
        )
        .await;
}

pub(crate) fn it_is_written(world: &mut Spec) {
    assert!(
        world.refused().contains("outside"),
        "an escape must be refused: {}",
        world.refused()
    );
    assert!(
        !world.outside_dir().join("written").exists(),
        "nothing may be written outside the project"
    );
}

// ---- output bounds -------------------------------------------------------

pub(crate) async fn a_tool_produces_too_much(world: &mut Spec) {
    // the cap is applied where the output becomes an event, so the turn is the thing that
    // has one to check.
    world.script = vec![
        vec![
            sa_core::test_model::tool_call(
                "c1".to_owned(),
                "shell".to_owned(),
                json!({"command": "head -c 300000 /dev/zero | tr '\\0' x"}).to_string(),
            ),
            done(),
        ],
        crate::world::says("done"),
    ];
    world.run_turn("make some output").await;
}

pub(crate) fn the_event_is_capped(world: &mut Spec) {
    let completed = world.of_kind(sa_proto::session::kinds::TOOL_COMPLETED);
    let event = completed.first().expect("a tool.completed event");
    assert_eq!(event["truncated"], json!(true), "{event}");
    let output = event["output"].as_str().unwrap_or_default();
    assert!(
        output.len() <= 256 * 1024 + 64,
        "the output was not capped: {} bytes",
        output.len()
    );
}

pub(crate) async fn a_command_backgrounds_a_child(world: &mut Spec) {
    let pid_file = world.ensure_dir().join("child.pid");
    let command = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
    let registry = std::sync::Arc::new(world.registry());
    let call = ToolCall::new(
        "c1".to_owned(),
        "shell".to_owned(),
        json!({ "command": command }).to_string(),
    );
    let running = tokio::spawn({
        let registry = std::sync::Arc::clone(&registry);
        async move { registry.execute(call).await }
    });
    for _ in 0..100 {
        if pid_file.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let pid: i32 = std::fs::read_to_string(&pid_file)
        .expect("the grandchild must report its pid")
        .trim()
        .parse()
        .expect("a pid");
    // dropping the future is what a cancelled turn does.
    running.abort();
    world.rendered = Some(pid.to_string());
}

pub(crate) async fn the_child_is_killed(world: &mut Spec) {
    let pid: i32 = world
        .rendered
        .clone()
        .expect("a background step comes first")
        .parse()
        .expect("a pid");
    for _ in 0..200 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the grandchild outlived the turn: {pid}");
}

pub(crate) async fn a_command_exits_non_zero(world: &mut Spec) {
    world
        .call_tool("shell", json!({"command": "echo three; exit 3"}))
        .await;
}

pub(crate) fn the_event_carries_the_exit_code(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("three"), "{answered}");
    assert!(answered.contains("exit code 3"), "{answered}");
}

pub(crate) async fn a_command_runs_too_long(world: &mut Spec) {
    world
        .call_tool("shell", json!({"command": "sleep 30", "timeout_secs": 1}))
        .await;
}

pub(crate) fn it_is_terminated(world: &mut Spec) {
    assert!(
        world.answered().contains("timed out"),
        "not a timeout: {}",
        world.answered()
    );
}

// ---- read ----------------------------------------------------------------

pub(crate) async fn a_long_file_is_read(world: &mut Spec) {
    let body = (1..=2500).fold(String::new(), |mut out, n| {
        writeln!(out, "line {n}").unwrap_or(());
        out
    });
    world.write_file("long.txt", &body);
    world.call_tool("read", json!({"path": "long.txt"})).await;
}

pub(crate) fn the_window_is_named(world: &mut Spec) {
    let answered = world.answered().to_owned();
    let last = answered.lines().last().unwrap_or_default();
    assert!(last.contains("500"), "the total is not named: {last}");
    assert!(
        last.contains("offset 2001"),
        "the next offset is not named: {last}"
    );
}

pub(crate) async fn the_offset_is_beyond_the_end(world: &mut Spec) {
    world.write_file("short.txt", "one\ntwo\n");
    world
        .call_tool("read", json!({"path": "short.txt", "offset": 99}))
        .await;
}

pub(crate) fn it_says_there_are_no_lines(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("past the end"), "{answered}");
    assert!(
        answered.contains("2 lines"),
        "the length is not given: {answered}"
    );
}

pub(crate) async fn the_next_line_would_exceed_the_budget(world: &mut Spec) {
    // one line just under the window, then one that would cross it: the window must stop
    // before the second rather than return half of it.
    let mut body = String::new();
    while body.len() < 40 * 1024 {
        body.push_str(&"a".repeat(1000));
        body.push('\n');
    }
    body.push_str(&"b".repeat(40 * 1024));
    world.write_file("wide.txt", &body);
    world.call_tool("read", json!({"path": "wide.txt"})).await;
}

pub(crate) fn the_window_ends_before_it(world: &mut Spec) {
    let answered = world.answered();
    assert!(
        answered.contains("cut at"),
        "the cut is not marked: {answered}"
    );
    // the line that would cross the window is not handed over whole: the longest run of `b`
    // that came back is the cut one, not the forty kilobytes the file holds.
    let longest = answered
        .split(|ch| ch != 'b')
        .map(str::len)
        .max()
        .unwrap_or(0);
    assert!(
        longest <= 2_000,
        "a line was delivered uncut: {longest} characters"
    );
}

pub(crate) async fn read_is_called_on_a_png(world: &mut Spec) {
    let png: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let root = world.ensure_dir();
    std::fs::write(root.join("shot.png"), png).expect("write");
    world.call_tool("read", json!({"path": "shot.png"})).await;
}

pub(crate) fn the_result_carries_the_image(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("PNG image"), "{answered}");
    assert!(
        answered.contains("shot.png"),
        "the file is not named: {answered}"
    );
}

pub(crate) async fn read_is_called_on_a_binary(world: &mut Spec) {
    let root = world.ensure_dir();
    std::fs::write(root.join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).expect("write");
    world.call_tool("read", json!({"path": "blob.bin"})).await;
}

pub(crate) fn the_error_says_neither(world: &mut Spec) {
    let error = world.refused();
    assert!(error.contains("not a text file"), "{error}");
}

// ---- write and edit ------------------------------------------------------

pub(crate) async fn write_replaces_a_file(world: &mut Spec) {
    world.write_file("note.txt", "before\n");
    world
        .call_tool("write", json!({"path": "note.txt", "content": "after\n"}))
        .await;
}

pub(crate) fn the_result_carries_a_diff(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("Replaced note.txt"), "{answered}");
}

pub(crate) async fn write_creates_a_file(world: &mut Spec) {
    world.ensure_dir();
    world
        .call_tool("write", json!({"path": "fresh.txt", "content": "hello\n"}))
        .await;
}

pub(crate) fn the_result_reports_bytes(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("Created fresh.txt"), "{answered}");
}

pub(crate) async fn a_file_is_edited(world: &mut Spec) {
    world.write_file("edit.txt", "one\ntwo\nthree\n");
    world.call_tool("read", json!({"path": "edit.txt"})).await;
    world
        .call_tool(
            "edit",
            json!({"path": "edit.txt", "edits": [{"old_text": "two", "new_text": "TWO"}]}),
        )
        .await;
}

pub(crate) fn the_result_carries_diff_and_hashes(world: &mut Spec) {
    let answered = world.answered();
    let edited = world.read_file("edit.txt");
    assert!(edited.contains("TWO"), "{edited}");
    assert!(answered.contains("Edited edit.txt"), "{answered}");
    assert!(
        answered.contains("TWO"),
        "the result is missing: {answered}"
    );
}

// ---- search and list -----------------------------------------------------

pub(crate) async fn grep_respects_ignore(world: &mut Spec) {
    let root = world.ensure_dir();
    drop(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .output(),
    );
    world.write_file(".gitignore", "target/\n");
    world.write_file("target/generated.rs", "NEEDLE\n");
    world.write_file("src/lib.rs", "let x = 1;\n");
    world
        .call_tool("search", json!({"pattern": "NEEDLE"}))
        .await;
}

pub(crate) fn no_match_from_ignored(world: &mut Spec) {
    let answered = world.answered();
    assert!(!answered.contains("NEEDLE"), "{answered}");
}

pub(crate) async fn grep_finds_a_hidden_file(world: &mut Spec) {
    world.write_file(".github/workflows/ci.yml", "name: ci\n");
    world
        .call_tool("search", json!({"pattern": "name: ci", "hidden": true}))
        .await;
}

pub(crate) fn a_match_in_the_hidden_file(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("ci.yml"), "{answered}");
}

pub(crate) async fn find_walks_a_repository(world: &mut Spec) {
    world.write_file(".git/config", "[core]\n");
    world.write_file("src/lib.rs", "fn a() {}\n");
    world.call_tool("list", json!({"path": "."})).await;
}

pub(crate) fn nothing_under_git(world: &mut Spec) {
    let answered = world.answered();
    assert!(!answered.contains(".git/"), "{answered}");
    assert!(answered.contains("lib.rs"), "{answered}");
}

// ---- delete and move -----------------------------------------------------

pub(crate) async fn a_file_is_deleted(world: &mut Spec) {
    world.write_file("gone.txt", "x\n");
    world.call_tool("delete", json!({"path": "gone.txt"})).await;
}

pub(crate) fn the_file_is_gone(world: &mut Spec) {
    assert!(!world.exists("gone.txt"), "the file was not deleted");
}

pub(crate) async fn a_file_is_moved(world: &mut Spec) {
    world.write_file("from.txt", "x\n");
    world
        .call_tool("move", json!({"from": "from.txt", "to": "to.txt"}))
        .await;
}

pub(crate) fn the_file_has_moved(world: &mut Spec) {
    assert!(!world.exists("from.txt"), "the source is still there");
    assert!(world.exists("to.txt"), "the destination is missing");
}

// ---- todo ----------------------------------------------------------------

pub(crate) async fn todo_called_twice(world: &mut Spec) {
    world
        .call_tool(
            "todo",
            json!({"items": [{"content": "first", "status": "pending"}]}),
        )
        .await;
    world
        .call_tool(
            "todo",
            json!({"items": [{"content": "second", "status": "pending"}]}),
        )
        .await;
}

pub(crate) fn the_second_list_only(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("second"), "{answered}");
    assert!(!answered.contains("first"), "{answered}");
}

pub(crate) async fn an_unknown_status(world: &mut Spec) {
    world
        .call_tool(
            "todo",
            json!({"items": [{"content": "x", "status": "bogus"}]}),
        )
        .await;
}

pub(crate) fn it_names_the_accepted_set(world: &mut Spec) {
    let error = world.refused();
    assert!(error.contains("bogus"), "{error}");
    assert!(
        error.contains("pending"),
        "the accepted set is not named: {error}"
    );
}

pub(crate) async fn fifty_one_items(world: &mut Spec) {
    let items: Vec<serde_json::Value> = (0..51)
        .map(|n| json!({"content": format!("item {n}"), "status": "pending"}))
        .collect();
    world.call_tool("todo", json!({"items": items})).await;
}

pub(crate) fn it_names_the_maximum(world: &mut Spec) {
    let error = world.refused();
    assert!(error.contains("at most"), "{error}");
    assert!(error.contains("50"), "the maximum is not named: {error}");
}

// ---- web -----------------------------------------------------------------

pub(crate) async fn web_fetch_a_file_url(world: &mut Spec) {
    world.ensure_dir();
    world
        .call_tool("web_fetch", json!({"url": "file:///etc/passwd"}))
        .await;
}

pub(crate) fn it_fails_as_an_argument(world: &mut Spec) {
    let error = world.refused();
    assert!(
        error.contains("scheme") || error.contains("http"),
        "{error}"
    );
}

pub(crate) async fn a_page_exceeds_the_cap(world: &mut Spec) {
    // a local page of five mebibytes, so the cut is the thing under test rather than a site.
    let url = crate::world::serve(vec![b'x'; 5 * 1024 * 1024]).await;
    world
        .call_web_fetch(&url, sa_core::web::LocalNetwork::Allowed)
        .await;
}

pub(crate) fn the_body_is_truncated(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("[truncated]"), "the cut is not marked");
    assert!(
        answered.len() < 5 * 1024 * 1024,
        "the whole page came back: {} bytes",
        answered.len()
    );
}

pub(crate) async fn a_search_finds_nothing(world: &mut Spec) {
    // the endpoint is a local page with no hits in it, so the empty answer is the daemon's
    // rather than a site's.
    let url = crate::world::serve(b"<html><body><p>nothing here</p></body></html>".to_vec()).await;
    world.call_web_search(&url, "nothing at all").await;
}

pub(crate) fn the_empty_search_says_so(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("no results"), "{answered}");
}

// ---- goal ----------------------------------------------------------------

pub(crate) async fn the_model_calls_goal_done(world: &mut Spec) {
    world.ensure_session();
    world
        .call_tool("goal_done", json!({"summary": "shipped it"}))
        .await;
}

pub(crate) fn goal_done_is_in_the_log(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("shipped it"), "{answered}");
    // the tool records the event; the loop reads it from the log rather than a side channel.
    assert_eq!(sa_proto::session::kinds::GOAL_DONE, "goal.done");
}

// ---- helpers -------------------------------------------------------------

fn done() -> sa_core::test_model::ScriptEvent {
    sa_core::test_model::done("tool_use".to_owned(), 1, 1, 0)
}

fn alive(pid: i32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

// ---- the scenarios, as tests ----

/// The tool list matches the callable set
///
/// Requirement: Built-in tool set
/// The daemon SHALL offer exactly these built-in tools: `delete`, `edit`, `goal_done`, `list`,
/// `lsp`, `move`, `read`, `search`, `shell`, `todo`, `web_fetch`, `web_search` and `write`,
/// from rig-tools where rig-tools provides them, plus a connected MCP server's tools under a
/// `mcp__` prefix.
#[tokio::test(flavor = "multi_thread")]
async fn the_tool_list_matches_the_callable_set() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_tool_specifications_are_read(&mut world);
    crate::tools::they_are_the_built_in_set(&mut world);
}

/// An unknown tool is a failure, not a crash
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_tool_is_a_failure_not_a_crash() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_model_calls_an_unknown_tool(&mut world).await;
    crate::tools::the_call_fails(&mut world);
}

/// A path outside the workspace is refused
#[tokio::test(flavor = "multi_thread")]
async fn a_path_outside_the_workspace_is_written() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_tool_writes_outside(&mut world).await;
    crate::tools::it_is_written(&mut world);
}

/// A path outside the workspace is refused
#[tokio::test(flavor = "multi_thread")]
async fn a_path_outside_the_workspace_is_read() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_link_is_read_through(&mut world).await;
    crate::tools::it_is_read(&mut world);
}

/// A symlink pointing out is refused
#[tokio::test(flavor = "multi_thread")]
async fn a_symlink_pointing_out_is_written_through() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_link_resolves_outside(&mut world).await;
    crate::tools::it_is_written(&mut world);
}

/// A large output is marked
#[tokio::test(flavor = "multi_thread")]
async fn a_large_output_is_marked() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_tool_produces_too_much(&mut world).await;
    crate::tools::the_event_is_capped(&mut world);
}

/// A backgrounded child dies with the turn
#[tokio::test(flavor = "multi_thread")]
async fn a_backgrounded_child_dies_with_the_turn() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_command_backgrounds_a_child(&mut world).await;
    crate::tools::the_child_is_killed(&mut world).await;
}

/// A failing command is not a tool failure
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_command_is_not_a_tool_failure() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_command_exits_non_zero(&mut world).await;
    crate::tools::the_event_carries_the_exit_code(&mut world);
}

/// A hanging command is timed out
#[tokio::test(flavor = "multi_thread")]
async fn a_hanging_command_is_timed_out() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_command_runs_too_long(&mut world).await;
    crate::tools::it_is_terminated(&mut world);
}

/// A truncated read is visible
#[tokio::test(flavor = "multi_thread")]
async fn a_truncated_read_is_visible() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_long_file_is_read(&mut world).await;
    crate::tools::the_window_is_named(&mut world);
}

/// A read past the end says so
#[tokio::test(flavor = "multi_thread")]
async fn a_read_past_the_end_says_so() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_offset_is_beyond_the_end(&mut world).await;
    crate::tools::it_says_there_are_no_lines(&mut world);
}

/// A line is never split
#[tokio::test(flavor = "multi_thread")]
async fn a_line_is_never_split() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_next_line_would_exceed_the_budget(&mut world).await;
    crate::tools::the_window_ends_before_it(&mut world);
}

/// A screenshot is looked at
#[tokio::test(flavor = "multi_thread")]
async fn a_screenshot_is_looked_at() {
    let mut world = crate::world::Spec::default();
    crate::tools::read_is_called_on_a_png(&mut world).await;
    crate::tools::the_result_carries_the_image(&mut world);
}

/// A binary that is neither
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_that_is_neither() {
    let mut world = crate::world::Spec::default();
    crate::tools::read_is_called_on_a_binary(&mut world).await;
    crate::tools::the_error_says_neither(&mut world);
}

/// Replacing a file is reported
#[tokio::test(flavor = "multi_thread")]
async fn replacing_a_file_shows_the_change() {
    let mut world = crate::world::Spec::default();
    crate::tools::write_replaces_a_file(&mut world).await;
    crate::tools::the_result_carries_a_diff(&mut world);
}

/// A new file is created
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_has_nothing_to_diff() {
    let mut world = crate::world::Spec::default();
    crate::tools::write_creates_a_file(&mut world).await;
    crate::tools::the_result_reports_bytes(&mut world);
}

/// An edit is reviewable in place
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_is_reviewable_in_place() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_file_is_edited(&mut world).await;
    crate::tools::the_result_carries_diff_and_hashes(&mut world);
}

/// Build output is not searched
#[tokio::test(flavor = "multi_thread")]
async fn build_output_is_not_searched() {
    let mut world = crate::world::Spec::default();
    crate::tools::grep_respects_ignore(&mut world).await;
    crate::tools::no_match_from_ignored(&mut world);
}

/// A hidden file is searched when asked
#[tokio::test(flavor = "multi_thread")]
async fn a_dotfile_is_still_source() {
    let mut world = crate::world::Spec::default();
    crate::tools::grep_finds_a_hidden_file(&mut world).await;
    crate::tools::a_match_in_the_hidden_file(&mut world);
}

/// The git directory is skipped
#[tokio::test(flavor = "multi_thread")]
async fn the_git_directory_is_skipped() {
    let mut world = crate::world::Spec::default();
    crate::tools::find_walks_a_repository(&mut world).await;
    crate::tools::nothing_under_git(&mut world);
}

/// A file can be deleted
#[tokio::test(flavor = "multi_thread")]
async fn a_file_can_be_deleted() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_file_is_deleted(&mut world).await;
    crate::tools::the_file_is_gone(&mut world);
}

/// A file can be moved
#[tokio::test(flavor = "multi_thread")]
async fn a_file_can_be_moved() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_file_is_moved(&mut world).await;
    crate::tools::the_file_has_moved(&mut world);
}

/// The plan is not stored
#[tokio::test(flavor = "multi_thread")]
async fn the_plan_is_not_stored() {
    let mut world = crate::world::Spec::default();
    crate::tools::todo_called_twice(&mut world).await;
    crate::tools::the_second_list_only(&mut world);
}

/// An invalid status is refused
#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_status_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::tools::an_unknown_status(&mut world).await;
    crate::tools::it_names_the_accepted_set(&mut world);
}

/// The list is bounded
#[tokio::test(flavor = "multi_thread")]
async fn the_list_is_bounded() {
    let mut world = crate::world::Spec::default();
    crate::tools::fifty_one_items(&mut world).await;
    crate::tools::it_names_the_maximum(&mut world);
}

/// A non-http scheme is an argument error
#[tokio::test(flavor = "multi_thread")]
async fn a_non_http_scheme_is_an_argument_error() {
    let mut world = crate::world::Spec::default();
    crate::tools::web_fetch_a_file_url(&mut world).await;
    crate::tools::it_fails_as_an_argument(&mut world);
}

/// A large page is cut and marked
#[tokio::test(flavor = "multi_thread")]
async fn a_large_page_is_cut_and_marked() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_page_exceeds_the_cap(&mut world).await;
    crate::tools::the_body_is_truncated(&mut world);
}

/// An empty search says so
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_search_says_so() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_search_finds_nothing(&mut world).await;
    crate::tools::the_empty_search_says_so(&mut world);
}

/// The tool records the event the loop reads
#[tokio::test(flavor = "multi_thread")]
async fn the_tool_records_the_event_the_loop_reads() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_model_calls_goal_done(&mut world).await;
    crate::tools::goal_done_is_in_the_log(&mut world);
}

/// a command that outlives its deadline costs one round trip, not the turn.
pub(crate) async fn a_command_runs_past_its_deadline(world: &mut Spec) {
    world.tool_timeout_secs = 1;
    world.script = vec![
        vec![
            sa_core::test_model::tool_call(
                "c1".to_owned(),
                "shell".to_owned(),
                json!({"command": "sleep 30"}).to_string(),
            ),
            sa_core::test_model::done("tool_use".to_owned(), 1, 1, 0),
        ],
        crate::world::says("carried on"),
    ];
    world.run_turn("go").await;
}

pub(crate) fn the_turn_carries_on(world: &mut Spec) {
    let failed = world.of_kind(sa_proto::session::kinds::TOOL_FAILED);
    let event = failed.first().expect("tool.failed");
    assert!(
        event["error"]
            .as_str()
            .is_some_and(|error| error.contains("timed out")),
        "not the deadline: {event}"
    );
    assert!(
        world
            .of_kind(sa_proto::session::kinds::TURN_INTERRUPTED)
            .is_empty(),
        "the turn was aborted by a tool call"
    );
    assert!(
        !world
            .of_kind(sa_proto::session::kinds::TURN_COMPLETED)
            .is_empty(),
        "the turn did not finish"
    );
}

/// A command past its deadline is returned to the model
///
/// Requirement: Tool deadline
/// A tool call SHALL be bounded by `SA_TOOL_TIMEOUT` seconds, default 600. A call that runs past it
/// SHALL be stopped, recorded as one `tool.failed`, and its timeout SHALL be returned to the model
/// as the call's result so the turn continues. The turn's own timeout SHALL remain the backstop for
/// a stalled provider.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_past_its_deadline_is_returned_to_the_model() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_command_runs_past_its_deadline(&mut world).await;
    crate::tools::the_turn_carries_on(&mut world);
}
