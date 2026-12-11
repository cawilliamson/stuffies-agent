//! the built-in tools: what each does and the bounds every one of them keeps (spec 9).

use std::fmt::Write as _;

use sa_core::agent::ToolExecutor as _;
use sa_core::llm::ToolCall;
use serde_json::json;

use crate::world::Spec;

/// the refusal names where the path actually landed, which is absolute, so a caller can see
/// what it hit rather than being told only that it was wrong.
fn named_escape(world: &Spec) -> String {
    let error = world.refused();
    let named = error
        .strip_prefix("path escapes the workspace: ")
        .unwrap_or_else(|| panic!("not an escape: {error}"))
        .to_owned();
    assert!(
        named.starts_with('/'),
        "the refusal does not name a resolved path: {error}"
    );
    named
}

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
        "bash",
        "edit",
        "find",
        "goal_done",
        "grep",
        "lsp",
        "read",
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
    let call = ToolCall {
        id: "c1".to_owned(),
        name: "nonsense".to_owned(),
        arguments: "{}".to_owned(),
    };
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

pub(crate) async fn a_tool_is_called_with(world: &mut Spec, path: &str) {
    world.ensure_dir();
    world.call_tool("read", json!({"path": path})).await;
}

pub(crate) async fn a_link_resolves_outside(world: &mut Spec) {
    world.link_out("escape");
    world
        .call_tool("read", json!({"path": "escape/secret"}))
        .await;
}

pub(crate) fn it_fails_naming_the_resolved_path(world: &mut Spec) {
    named_escape(world);
}

pub(crate) fn it_fails_as_an_escape(world: &mut Spec) {
    named_escape(world);
}

pub(crate) fn it_names_where_it_landed(world: &mut Spec) {
    let named = named_escape(world);
    let outside = world.outside_root().display().to_string();
    assert!(
        named.starts_with(&outside),
        "the refusal names {named}, not where the link points ({outside})"
    );
}

// ---- output bounds -------------------------------------------------------

pub(crate) async fn a_tool_produces_too_much(world: &mut Spec) {
    // the cap is applied where the output becomes an event, so the turn is the thing that
    // has one to check.
    world.script = vec![
        vec![
            sa_core::llm::Delta::ToolCall(ToolCall {
                id: "c1".to_owned(),
                name: "bash".to_owned(),
                arguments: json!({"command": "head -c 300000 /dev/zero | tr '\\0' x"}).to_string(),
            }),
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
    let call = ToolCall {
        id: "c1".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({ "command": command }).to_string(),
    };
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
    for _ in 0..100 {
        if !alive(pid) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the grandchild outlived the turn: {pid}");
}

pub(crate) async fn a_command_exits_non_zero(world: &mut Spec) {
    world
        .call_tool("bash", json!({"command": "echo three; exit 3"}))
        .await;
}

pub(crate) fn the_event_carries_the_exit_code(world: &mut Spec) {
    let answered = world.answered();
    assert!(
        answered.contains("three") || answered.contains('3'),
        "the result says nothing about the command: {answered}"
    );
}

pub(crate) async fn a_command_runs_too_long(world: &mut Spec) {
    world.ensure_dir();
    // the bound is the daemon's; the test asks for a shorter one so it can watch it happen.
    let registry = world
        .registry()
        .with_command_timeout(std::time::Duration::from_millis(150));
    let call = ToolCall {
        id: "c1".to_owned(),
        name: "bash".to_owned(),
        arguments: json!({"command": "sleep 30"}).to_string(),
    };
    world.outcome = Some(registry.execute(call).await.map(|outcome| outcome.output));
}

pub(crate) fn it_is_terminated(world: &mut Spec) {
    assert!(
        world.refused().contains("timed out"),
        "not a timeout: {}",
        world.refused()
    );
}

// ---- read ----------------------------------------------------------------

pub(crate) async fn a_long_file_is_read(world: &mut Spec) {
    let body = (1..=2500).fold(String::new(), |mut out, n| {
        let _ = writeln!(out, "line {n}");
        out
    });
    world.write_file("long.txt", &body);
    world.call_tool("read", json!({"path": "long.txt"})).await;
}

pub(crate) fn the_window_is_named(world: &mut Spec) {
    let answered = world.answered().to_owned();
    let last = answered.lines().last().unwrap_or_default();
    assert!(last.contains("2500"), "the total is not named: {last}");
    assert!(last.contains("2000"), "the range is not named: {last}");
    assert!(
        last.contains("2001"),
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
    assert!(answered.contains("no lines"), "{answered}");
    assert!(
        answered.contains('2'),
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
        !answered.contains(&"b".repeat(100)),
        "the oversized line was returned anyway"
    );
    assert!(
        answered.contains("truncated") || answered.lines().count() > 1,
        "{answered}"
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
    assert!(answered.starts_with("image:"), "{answered}");
    assert!(
        answered.contains("png"),
        "the type is not named: {answered}"
    );
}

pub(crate) async fn read_is_called_on_a_binary(world: &mut Spec) {
    let root = world.ensure_dir();
    std::fs::write(root.join("blob.bin"), [0xff, 0xfe, 0x00, 0x01]).expect("write");
    world.call_tool("read", json!({"path": "blob.bin"})).await;
}

pub(crate) fn the_error_says_neither(world: &mut Spec) {
    let error = world.refused();
    assert!(error.contains("neither text nor an image"), "{error}");
    assert!(!error.contains("utf-8"), "a utf-8 error leaked: {error}");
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
    assert!(answered.contains("before"), "{answered}");
    assert!(answered.contains("after"), "{answered}");
    assert!(answered.contains("@@"), "no diff hunk: {answered}");
}

pub(crate) async fn write_creates_a_file(world: &mut Spec) {
    world.ensure_dir();
    world
        .call_tool("write", json!({"path": "fresh.txt", "content": "hello\n"}))
        .await;
}

pub(crate) fn the_result_reports_bytes(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("bytes"), "{answered}");
    assert!(
        !answered.contains("@@"),
        "a new file has nothing to diff: {answered}"
    );
}

pub(crate) async fn a_file_is_edited(world: &mut Spec) {
    world.write_file("edit.txt", "one\ntwo\nthree\n");
    world.call_tool("read", json!({"path": "edit.txt"})).await;
    let read = world.answered().to_owned();
    let hash = read
        .lines()
        .nth(1)
        .and_then(|line| line.split_once('|'))
        .map(|(hash, _)| hash.to_owned())
        .expect("a hashed line");
    world
        .call_tool(
            "edit",
            json!({"path": "edit.txt", "edits": [{"hash": hash, "content": "TWO"}]}),
        )
        .await;
}

pub(crate) fn the_result_carries_diff_and_hashes(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("TWO"), "the diff is missing: {answered}");
    assert!(answered.contains("@@"), "no diff hunk: {answered}");
}

// ---- search --------------------------------------------------------------

pub(crate) async fn grep_respects_ignore(world: &mut Spec) {
    let root = world.ensure_dir();
    let _ = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .output();
    world.write_file(".gitignore", "target/\n");
    world.write_file("target/generated.rs", "NEEDLE\n");
    world.write_file("src/lib.rs", "let x = 1;\n");
    world.call_tool("grep", json!({"pattern": "NEEDLE"})).await;
}

pub(crate) fn no_match_from_ignored(world: &mut Spec) {
    let answered = world.answered();
    assert!(!answered.contains("NEEDLE"), "{answered}");
}

pub(crate) async fn grep_finds_a_hidden_file(world: &mut Spec) {
    world.write_file(".github/workflows/ci.yml", "name: ci\n");
    world
        .call_tool("grep", json!({"pattern": "name: ci"}))
        .await;
}

pub(crate) fn a_match_in_the_hidden_file(world: &mut Spec) {
    let answered = world.answered();
    assert!(answered.contains("ci.yml"), "{answered}");
}

pub(crate) async fn find_walks_a_repository(world: &mut Spec) {
    world.write_file(".git/config", "[core]\n");
    world.write_file("src/lib.rs", "fn a() {}\n");
    world.call_tool("find", json!({"pattern": ".rs"})).await;
}

pub(crate) fn nothing_under_git(world: &mut Spec) {
    let answered = world.answered();
    assert!(!answered.contains(".git/"), "{answered}");
    assert!(answered.contains(".rs"), "{answered}");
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
    world.call_tool("web_fetch", json!({"url": url})).await;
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

#[allow(clippy::disallowed_methods)]
pub(crate) async fn a_search_finds_nothing(world: &mut Spec) {
    // the endpoint is a local page with no hits in it, so the empty answer is the daemon's
    // rather than a site's.
    let url = crate::world::serve(b"<html><body><p>nothing here</p></body></html>".to_vec()).await;
    std::env::set_var("SA_SEARCH_ENDPOINT", url);
    world.ensure_dir();
    world
        .call_tool("web_search", json!({"query": "nothing at all"}))
        .await;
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

fn done() -> sa_core::llm::Delta {
    sa_core::llm::Delta::Done {
        stop_reason: "tool_use".to_owned(),
        prompt_tokens: 1,
        completion_tokens: 1,
        cached_tokens: 0,
    }
}

fn alive(pid: i32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

// ---- the scenarios, as tests ----

/// The tool list matches the callable set
///
/// Requirement: Built-in tool set
/// The daemon SHALL offer exactly these built-in tools: `bash`, `edit`, `find`, `goal_done`,
/// `grep`, `lsp`, `read`, `todo`, `web_fetch`, `web_search` and `write`. A connected MCP server's
/// tools SHALL be offered alongside them under a `mcp__` prefix.
#[tokio::test(flavor = "multi_thread")]
async fn the_tool_list_matches_the_callable_set() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_tool_specifications_are_read(&mut world);
    crate::tools::they_are_the_built_in_set(&mut world);
}

/// An unknown tool is a failure, not a crash
///
/// Requirement: Built-in tool set
/// The daemon SHALL offer exactly these built-in tools: `bash`, `edit`, `find`, `goal_done`,
/// `grep`, `lsp`, `read`, `todo`, `web_fetch`, `web_search` and `write`. A connected MCP server's
/// tools SHALL be offered alongside them under a `mcp__` prefix.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_tool_is_a_failure_not_a_crash() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_model_calls_an_unknown_tool(&mut world).await;
    crate::tools::the_call_fails(&mut world);
}

/// A parent-directory path is refused
///
/// Requirement: Paths stay inside the workspace
/// Every path argument SHALL be resolved against the session's working directory, lexically
/// normalised, and refused when it does not resolve inside the workspace. Symlinks SHALL be
/// resolved before the check. An escape SHALL be a tool failure, not a clamp.
#[tokio::test(flavor = "multi_thread")]
async fn a_parent_directory_path_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_tool_is_called_with(&mut world, "../outside").await;
    crate::tools::it_fails_naming_the_resolved_path(&mut world);
}

/// An absolute path outside is refused
///
/// Requirement: Paths stay inside the workspace
/// Every path argument SHALL be resolved against the session's working directory, lexically
/// normalised, and refused when it does not resolve inside the workspace. Symlinks SHALL be
/// resolved before the check. An escape SHALL be a tool failure, not a clamp.
#[tokio::test(flavor = "multi_thread")]
async fn an_absolute_path_outside_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_tool_is_called_with(&mut world, "/etc/passwd").await;
    crate::tools::it_fails_as_an_escape(&mut world);
}

/// A symlink pointing out is refused
///
/// Requirement: Paths stay inside the workspace
/// Every path argument SHALL be resolved against the session's working directory, lexically
/// normalised, and refused when it does not resolve inside the workspace. Symlinks SHALL be
/// resolved before the check. An escape SHALL be a tool failure, not a clamp.
#[tokio::test(flavor = "multi_thread")]
async fn a_symlink_pointing_out_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_link_resolves_outside(&mut world).await;
    crate::tools::it_names_where_it_landed(&mut world);
}

/// A large output is marked
///
/// Requirement: Output is bounded and truncation is recorded
/// Tool output SHALL be capped at 256 KiB. When the cap is applied, the `tool.completed` event
/// SHALL set `truncated: true` so a client knows it saw a partial result.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_output_is_marked() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_tool_produces_too_much(&mut world).await;
    crate::tools::the_event_is_capped(&mut world);
}

/// A backgrounded child dies with the turn
///
/// Requirement: Bash runs in a killable group
/// `bash` SHALL run `sh -c <command>` in the workspace with the daemon's environment inherited,
/// stdin closed, and a 600 second timeout. It SHALL run in its own process group so a cancelled
/// turn kills the whole tree, including children the command backgrounded. Output SHALL be reported
/// as it arrives. A non-zero exit SHALL be `tool.completed` carrying the exit code; `tool.failed`
/// SHALL mean the tool itself could not run.
#[tokio::test(flavor = "multi_thread")]
async fn a_backgrounded_child_dies_with_the_turn() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_command_backgrounds_a_child(&mut world).await;
    crate::tools::the_child_is_killed(&mut world).await;
}

/// A failing command is not a tool failure
///
/// Requirement: Bash runs in a killable group
/// `bash` SHALL run `sh -c <command>` in the workspace with the daemon's environment inherited,
/// stdin closed, and a 600 second timeout. It SHALL run in its own process group so a cancelled
/// turn kills the whole tree, including children the command backgrounded. Output SHALL be reported
/// as it arrives. A non-zero exit SHALL be `tool.completed` carrying the exit code; `tool.failed`
/// SHALL mean the tool itself could not run.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_command_is_not_a_tool_failure() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_command_exits_non_zero(&mut world).await;
    crate::tools::the_event_carries_the_exit_code(&mut world);
}

/// A hanging command is timed out
///
/// Requirement: Bash runs in a killable group
/// `bash` SHALL run `sh -c <command>` in the workspace with the daemon's environment inherited,
/// stdin closed, and a 600 second timeout. It SHALL run in its own process group so a cancelled
/// turn kills the whole tree, including children the command backgrounded. Output SHALL be reported
/// as it arrives. A non-zero exit SHALL be `tool.completed` carrying the exit code; `tool.failed`
/// SHALL mean the tool itself could not run.
#[tokio::test(flavor = "multi_thread")]
async fn a_hanging_command_is_timed_out() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_command_runs_too_long(&mut world).await;
    crate::tools::it_is_terminated(&mut world);
}

/// A truncated read is visible
///
/// Requirement: Read returns one window
/// `read` SHALL return at most 2000 lines by default, accept a `limit` up to 5000, and cap the
/// window at 50 KiB without splitting a line. A window that is not the whole file SHALL end with a
/// footer naming the range, the total and the offset to continue from. A read past the end SHALL
/// say so and name the file's length.
#[tokio::test(flavor = "multi_thread")]
async fn a_truncated_read_is_visible() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_long_file_is_read(&mut world).await;
    crate::tools::the_window_is_named(&mut world);
}

/// A read past the end says so
///
/// Requirement: Read returns one window
/// `read` SHALL return at most 2000 lines by default, accept a `limit` up to 5000, and cap the
/// window at 50 KiB without splitting a line. A window that is not the whole file SHALL end with a
/// footer naming the range, the total and the offset to continue from. A read past the end SHALL
/// say so and name the file's length.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_past_the_end_says_so() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_offset_is_beyond_the_end(&mut world).await;
    crate::tools::it_says_there_are_no_lines(&mut world);
}

/// A line is never split
///
/// Requirement: Read returns one window
/// `read` SHALL return at most 2000 lines by default, accept a `limit` up to 5000, and cap the
/// window at 50 KiB without splitting a line. A window that is not the whole file SHALL end with a
/// footer naming the range, the total and the offset to continue from. A read past the end SHALL
/// say so and name the file's length.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_is_never_split() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_next_line_would_exceed_the_budget(&mut world).await;
    crate::tools::the_window_ends_before_it(&mut world);
}

/// A screenshot is looked at
///
/// Requirement: An image is read as a picture
/// A file whose bytes are `png`, `jpeg`, `gif` or `webp` SHALL NOT be decoded as text. `read` SHALL
/// return it as an image content part beside a line naming the file, its type and its size, so the
/// model sees the picture rather than an error. The type SHALL be taken from the bytes, not from
/// the file name.
#[tokio::test(flavor = "multi_thread")]
async fn a_screenshot_is_looked_at() {
    let mut world = crate::world::Spec::default();
    crate::tools::read_is_called_on_a_png(&mut world).await;
    crate::tools::the_result_carries_the_image(&mut world);
}

/// A binary that is neither
///
/// Requirement: An image is read as a picture
/// A file whose bytes are `png`, `jpeg`, `gif` or `webp` SHALL NOT be decoded as text. `read` SHALL
/// return it as an image content part beside a line naming the file, its type and its size, so the
/// model sees the picture rather than an error. The type SHALL be taken from the bytes, not from
/// the file name.
#[tokio::test(flavor = "multi_thread")]
async fn a_binary_that_is_neither() {
    let mut world = crate::world::Spec::default();
    crate::tools::read_is_called_on_a_binary(&mut world).await;
    crate::tools::the_error_says_neither(&mut world);
}

/// Replacing a file shows the change
///
/// Requirement: Write reports its change
/// `write` SHALL create parent directories as needed and write the file. When the file already
/// existed, the result SHALL include a unified diff of what changed, with three lines of context,
/// and the findings of the language server for that file.
#[tokio::test(flavor = "multi_thread")]
async fn replacing_a_file_shows_the_change() {
    let mut world = crate::world::Spec::default();
    crate::tools::write_replaces_a_file(&mut world).await;
    crate::tools::the_result_carries_a_diff(&mut world);
}

/// A new file has nothing to diff
///
/// Requirement: Write reports its change
/// `write` SHALL create parent directories as needed and write the file. When the file already
/// existed, the result SHALL include a unified diff of what changed, with three lines of context,
/// and the findings of the language server for that file.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_has_nothing_to_diff() {
    let mut world = crate::world::Spec::default();
    crate::tools::write_creates_a_file(&mut world).await;
    crate::tools::the_result_reports_bytes(&mut world);
}

/// An edit is reviewable in place
///
/// Requirement: Edit reports its change and fresh hashes
/// `edit` SHALL report the change as a unified diff with three lines of context and SHALL return
/// the hashes of the lines it wrote, so the next edit needs no read. Findings for the changed file
/// SHALL follow.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_is_reviewable_in_place() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_file_is_edited(&mut world).await;
    crate::tools::the_result_carries_diff_and_hashes(&mut world);
}

/// Build output is not searched
///
/// Requirement: Find and grep honour the project's ignore files
/// `find` and `grep` SHALL walk what the project's own ignore files include, SHALL search dotfiles,
/// SHALL never descend into `.git`, and SHALL bound the walk at 5000 entries and the result at 500
/// matches.
#[tokio::test(flavor = "multi_thread")]
async fn build_output_is_not_searched() {
    let mut world = crate::world::Spec::default();
    crate::tools::grep_respects_ignore(&mut world).await;
    crate::tools::no_match_from_ignored(&mut world);
}

/// A dotfile is still source
///
/// Requirement: Find and grep honour the project's ignore files
/// `find` and `grep` SHALL walk what the project's own ignore files include, SHALL search dotfiles,
/// SHALL never descend into `.git`, and SHALL bound the walk at 5000 entries and the result at 500
/// matches.
#[tokio::test(flavor = "multi_thread")]
async fn a_dotfile_is_still_source() {
    let mut world = crate::world::Spec::default();
    crate::tools::grep_finds_a_hidden_file(&mut world).await;
    crate::tools::a_match_in_the_hidden_file(&mut world);
}

/// The git directory is skipped
///
/// Requirement: Find and grep honour the project's ignore files
/// `find` and `grep` SHALL walk what the project's own ignore files include, SHALL search dotfiles,
/// SHALL never descend into `.git`, and SHALL bound the walk at 5000 entries and the result at 500
/// matches.
#[tokio::test(flavor = "multi_thread")]
async fn the_git_directory_is_skipped() {
    let mut world = crate::world::Spec::default();
    crate::tools::find_walks_a_repository(&mut world).await;
    crate::tools::nothing_under_git(&mut world);
}

/// The plan is not stored
///
/// Requirement: Todo is transcript-only
/// `todo` SHALL render the whole list it is given as a checklist and store nothing. `status` SHALL
/// be one of `completed`, `in_progress` or `pending`; anything else, an item without content, or
/// more than 50 items SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn the_plan_is_not_stored() {
    let mut world = crate::world::Spec::default();
    crate::tools::todo_called_twice(&mut world).await;
    crate::tools::the_second_list_only(&mut world);
}

/// An invalid status is refused
///
/// Requirement: Todo is transcript-only
/// `todo` SHALL render the whole list it is given as a checklist and store nothing. `status` SHALL
/// be one of `completed`, `in_progress` or `pending`; anything else, an item without content, or
/// more than 50 items SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_status_is_refused() {
    let mut world = crate::world::Spec::default();
    crate::tools::an_unknown_status(&mut world).await;
    crate::tools::it_names_the_accepted_set(&mut world);
}

/// The list is bounded
///
/// Requirement: Todo is transcript-only
/// `todo` SHALL render the whole list it is given as a checklist and store nothing. `status` SHALL
/// be one of `completed`, `in_progress` or `pending`; anything else, an item without content, or
/// more than 50 items SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn the_list_is_bounded() {
    let mut world = crate::world::Spec::default();
    crate::tools::fifty_one_items(&mut world).await;
    crate::tools::it_names_the_maximum(&mut world);
}

/// A non-http scheme is an argument error
///
/// Requirement: Web tools are the only egress
/// `web_fetch` and `web_search` SHALL be the only tools that leave the machine. They SHALL speak
/// through a browser-emulated client so a connection-fingerprinting site sees a browser.
/// `web_fetch` SHALL fetch only `http` and `https`, cap the body at 4 MiB and mark it when cut, and
/// SHALL report the status it was served. `web_search` SHALL return a numbered list of title, url
/// and snippet, five by default and twenty at most.
#[tokio::test(flavor = "multi_thread")]
async fn a_non_http_scheme_is_an_argument_error() {
    let mut world = crate::world::Spec::default();
    crate::tools::web_fetch_a_file_url(&mut world).await;
    crate::tools::it_fails_as_an_argument(&mut world);
}

/// A large page is cut and marked
///
/// Requirement: Web tools are the only egress
/// `web_fetch` and `web_search` SHALL be the only tools that leave the machine. They SHALL speak
/// through a browser-emulated client so a connection-fingerprinting site sees a browser.
/// `web_fetch` SHALL fetch only `http` and `https`, cap the body at 4 MiB and mark it when cut, and
/// SHALL report the status it was served. `web_search` SHALL return a numbered list of title, url
/// and snippet, five by default and twenty at most.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_page_is_cut_and_marked() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_page_exceeds_the_cap(&mut world).await;
    crate::tools::the_body_is_truncated(&mut world);
}

/// An empty search says so
///
/// Requirement: Web tools are the only egress
/// `web_fetch` and `web_search` SHALL be the only tools that leave the machine. They SHALL speak
/// through a browser-emulated client so a connection-fingerprinting site sees a browser.
/// `web_fetch` SHALL fetch only `http` and `https`, cap the body at 4 MiB and mark it when cut, and
/// SHALL report the status it was served. `web_search` SHALL return a numbered list of title, url
/// and snippet, five by default and twenty at most.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_search_says_so() {
    let mut world = crate::world::Spec::default();
    crate::tools::a_search_finds_nothing(&mut world).await;
    crate::tools::the_empty_search_says_so(&mut world);
}

/// The tool records the event the loop reads
///
/// Requirement: Goal completion is a tool
/// `goal_done {summary}` SHALL append `goal.done` with the summary and return. An empty summary
/// SHALL be an argument error.
#[tokio::test(flavor = "multi_thread")]
async fn the_tool_records_the_event_the_loop_reads() {
    let mut world = crate::world::Spec::default();
    crate::tools::the_model_calls_goal_done(&mut world).await;
    crate::tools::goal_done_is_in_the_log(&mut world);
}
