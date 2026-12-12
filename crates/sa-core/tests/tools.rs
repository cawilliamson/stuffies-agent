//! tool execution against a real filesystem (spec 9).
#![allow(clippy::expect_used, clippy::panic)]

use std::path::PathBuf;

use sa_core::agent::ToolExecutor;
use sa_core::llm::ToolCall;
use sa_core::tools::ToolRegistry;
use serde_json::json;

fn registry(workspace: &std::path::Path) -> ToolRegistry {
    ToolRegistry::new(workspace.to_path_buf())
}

fn call(name: &str, args: &serde_json::Value) -> ToolCall {
    ToolCall {
        id: "c1".to_owned(),
        name: name.to_owned(),
        arguments: args.to_string(),
    }
}

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").expect("write");
    std::fs::create_dir_all(dir.path().join("src")).expect("mkdir");
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn hello() {}\n").expect("write");
    dir
}

async fn run(
    registry: &ToolRegistry,
    name: &str,
    args: serde_json::Value,
) -> Result<String, String> {
    registry
        .execute(call(name, &args))
        .await
        .map(|outcome| outcome.output)
}

#[tokio::test]
async fn read_returns_file_contents() {
    let dir = workspace();
    let reg = registry(dir.path());

    // the default form is addressable: every line carries the hash that names it.
    let hashed = run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");
    let line = hashed.lines().next().expect("a line");
    let (hash, content) = line.split_once('|').expect("hash|content");
    assert_eq!(hash.len(), 6, "a six character hash: {line:?}");
    assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()), "{line:?}");
    assert_eq!(content, "fn main() {}", "the text is untouched");

    // and the raw form is one flag away.
    let raw = run(&reg, "read", json!({"path": "main.rs", "hashline": false}))
        .await
        .expect("read");
    assert_eq!(raw, "fn main() {}\n");
}

#[tokio::test]
async fn write_creates_a_file_and_reports_size() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(
        &reg,
        "write",
        json!({"path": "new.txt", "content": "hello"}),
    )
    .await
    .expect("write");
    assert!(out.contains('5'), "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new.txt")).expect("read"),
        "hello"
    );
}

#[tokio::test]
async fn write_creates_missing_parent_directories() {
    let dir = workspace();
    let reg = registry(dir.path());
    run(&reg, "write", json!({"path": "a/b/c.txt", "content": "x"}))
        .await
        .expect("write");
    assert!(dir.path().join("a/b/c.txt").exists());
}

#[tokio::test]
async fn edit_replaces_one_unique_occurrence() {
    let dir = workspace();
    let reg = registry(dir.path());
    run(
        &reg,
        "edit",
        json!({"path": "main.rs", "old": "fn main()", "new": "fn other()"}),
    )
    .await
    .expect("edit");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("main.rs")).expect("read"),
        "fn other() {}\n"
    );
}

#[tokio::test]
async fn edit_refuses_an_ambiguous_match() {
    let dir = workspace();
    std::fs::write(dir.path().join("dup.txt"), "x x").expect("write");
    let reg = registry(dir.path());
    let err = run(
        &reg,
        "edit",
        json!({"path": "dup.txt", "old": "x", "new": "y"}),
    )
    .await
    .expect_err("ambiguous edit must be refused");
    assert!(err.contains("exactly one"), "{err}");
}

#[tokio::test]
async fn find_matches_names() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "find", json!({"pattern": "lib.rs"}))
        .await
        .expect("find");
    assert!(out.contains("src/lib.rs"), "{out}");
}

#[tokio::test]
async fn grep_returns_matching_lines() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "grep", json!({"pattern": "pub fn"}))
        .await
        .expect("grep");
    assert!(out.contains("src/lib.rs:1"), "{out}");
    assert!(out.contains("pub fn hello"), "{out}");
}

#[tokio::test]
async fn bash_runs_a_command() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "bash", json!({"command": "echo hi"}))
        .await
        .expect("bash");
    // no section headers: the output is what the command printed, and nothing else.
    assert_eq!(out.trim(), "hi", "unexpected output: {out}");
}

#[tokio::test]
async fn bash_reports_the_exit_code_structurally() {
    let dir = workspace();
    let reg = registry(dir.path());
    let outcome = reg
        .execute(call("bash", &json!({"command": "exit 3"})))
        .await
        .expect("bash");
    assert_eq!(outcome.exit_code, Some(3), "the exit code must be reported");
}

#[tokio::test]
async fn bash_merges_stdout_and_stderr() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "bash", json!({"command": "echo out; echo err 1>&2"}))
        .await
        .expect("bash");
    assert!(out.contains("out"), "{out}");
    assert!(out.contains("err"), "{out}");
    assert!(!out.contains("--- stdout ---"), "no headers: {out}");
}

#[tokio::test]
async fn bash_reports_a_non_zero_exit_as_a_result_not_a_failure() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "bash", json!({"command": "git status"})).await;
    // git status in a non-repo exits non-zero; that is a result, not a tool error
    assert!(out.is_ok(), "{out:?}");
}

#[tokio::test]
async fn a_path_escaping_the_workspace_is_refused() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(&reg, "read", json!({"path": "../outside.txt"}))
        .await
        .expect_err("escape must be refused");
    assert!(err.contains("escapes"), "{err}");
}

#[tokio::test]
async fn bash_runs_in_the_workspace() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "bash", json!({"command": "pwd"}))
        .await
        .expect("bash");
    let expected: PathBuf = std::fs::canonicalize(dir.path()).expect("canonical");
    assert!(out.contains(expected.to_str().expect("utf8")), "{out}");
}

#[tokio::test]
async fn an_unknown_tool_is_refused() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(&reg, "nope", json!({}))
        .await
        .expect_err("unknown tool");
    assert!(err.contains("unknown tool"), "{err}");
}

#[tokio::test]
async fn bash_inherits_the_environment_it_was_started_with() {
    let dir = workspace();
    let reg = registry(dir.path());
    let inherited = std::env::var("PATH").expect("PATH in the test process");

    let out = reg
        .execute(call("bash", &json!({"command": "printf '%s' \"$PATH\""})))
        .await
        .expect("bash");

    assert_eq!(
        out.output.trim(),
        inherited.trim(),
        "a command must see the daemon's PATH, not one rebuilt for it"
    );
}

#[tokio::test]
async fn bash_inherits_variables_beyond_path() {
    let dir = workspace();
    let reg = registry(dir.path());
    let expected = std::env::var("HOME").expect("HOME in the test process");

    let out = reg
        .execute(call("bash", &json!({"command": "printf '%s' \"$HOME\""})))
        .await
        .expect("bash");

    assert_eq!(out.output.trim(), expected.trim());
}

#[tokio::test]
async fn web_fetch_refuses_a_scheme_it_cannot_speak() {
    // the check runs before any request, so this test needs no network.
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(&reg, "web_fetch", json!({"url": "ftp://example.com/file"}))
        .await
        .expect_err("ftp is not fetched");
    assert!(err.contains("only http and https"), "{err}");
}

#[tokio::test]
async fn web_search_refuses_an_empty_query() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(&reg, "web_search", json!({"query": "   "}))
        .await
        .expect_err("an empty query is an argument error");
    assert!(err.contains("empty query"), "{err}");
}

#[tokio::test]
#[ignore = "network"]
async fn web_fetch_is_reachable_by_name() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "web_fetch", json!({"url": "https://example.com"}))
        .await
        .expect("web_fetch");
    assert!(out.contains("Example Domain"), "{out}");
}

#[tokio::test]
async fn a_search_respects_the_projects_own_ignore_files() {
    // the regression: a plain directory walk searched the build output and the git
    // directory, so a grep returned noise from artifacts rather than the source.
    let dir = workspace();
    std::fs::create_dir_all(dir.path().join(".git")).expect("git dir");
    std::fs::write(dir.path().join(".git/HEAD"), "needle\n").expect("write");
    std::fs::write(dir.path().join(".gitignore"), "build/\n").expect("gitignore");
    std::fs::create_dir_all(dir.path().join("build")).expect("build dir");
    std::fs::write(dir.path().join("build/generated.rs"), "needle\n").expect("write");
    std::fs::write(dir.path().join("kept.rs"), "needle\n").expect("write");

    let registry = registry(dir.path());
    let hits = run(&registry, "grep", json!({"pattern": "needle"}))
        .await
        .expect("grep");

    assert!(hits.contains("kept.rs"), "the source is searched: {hits}");
    assert!(
        !hits.contains("build/generated.rs"),
        "ignored build output is not searched: {hits}"
    );
    assert!(
        !hits.contains(".git/"),
        "the git directory is not searched: {hits}"
    );

    let found = run(&registry, "find", json!({"pattern": "generated"}))
        .await
        .expect("find");
    assert!(
        found.is_empty(),
        "a find does not report an ignored file: {found}"
    );
}

#[tokio::test]
async fn a_running_command_reports_its_output_as_it_arrives() {
    // the live view: a build says what it is doing while it does it, rather than looking
    // like a hung command until it ends.
    use std::sync::Mutex;

    struct Record(Mutex<Vec<String>>);

    impl sa_core::agent::OutputSink for Record {
        fn output(&self, call_id: &str, chunk: &str) {
            assert_eq!(call_id, "c1", "a chunk names the call it belongs to");
            if let Ok(mut seen) = self.0.lock() {
                seen.push(chunk.to_owned());
            }
        }
    }

    let dir = workspace();
    let registry = registry(dir.path());
    let sink = Record(Mutex::new(Vec::new()));
    let outcome = registry
        .execute_streaming(
            call("bash", &json!({"command": "echo one; echo two"})),
            &sink,
        )
        .await
        .expect("run");

    assert!(outcome.output.contains("one"), "{outcome:?}");
    assert!(outcome.output.contains("two"), "{outcome:?}");
    let seen = sink.0.lock().expect("lock");
    assert!(
        !seen.is_empty(),
        "the output must be reported before the command ends"
    );
    assert!(
        seen.concat().contains("one"),
        "the live chunks carry the output: {seen:?}"
    );
}

/// a file body of `count` numbered lines, as the ranged-read tests need.
fn numbered(count: usize) -> String {
    use std::fmt::Write as _;

    let mut body = String::new();
    for n in 1..=count {
        let _ = writeln!(body, "line {n}");
    }
    body
}

/// the hash a rendered read gives a line, so an edit can name it.
fn hash_for(rendered: &str, needle: &str) -> String {
    rendered
        .lines()
        .find(|line| line.ends_with(needle))
        .and_then(|line| line.split_once('|'))
        .map_or_else(
            || panic!("{needle} is not in the read output"),
            |(hash, _)| hash.to_owned(),
        )
}

#[tokio::test]
async fn an_edit_can_name_a_line_by_the_hash_read_gave_it() {
    let dir = workspace();
    let reg = registry(dir.path());
    let rendered = run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");
    let hash = hash_for(&rendered, "fn main() {}");

    let out = run(
        &reg,
        "edit",
        json!({"path": "main.rs", "edits": [{"hash": hash, "content": "fn main() { run(); }"}]}),
    )
    .await
    .expect("edit by hash");
    assert!(out.contains("edited main.rs"), "{out}");

    let written = std::fs::read_to_string(dir.path().join("main.rs")).expect("read back");
    assert_eq!(written, "fn main() { run(); }\n");
}

#[tokio::test]
async fn an_edit_by_hash_refuses_a_line_that_changed_underneath_it() {
    // the whole point: a hash that no longer matches is refused rather than overwriting
    // text the model has not seen.
    let dir = workspace();
    let reg = registry(dir.path());
    let rendered = run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");
    let stale = hash_for(&rendered, "fn main() {}");

    // something else edits the file first.
    std::fs::write(dir.path().join("main.rs"), "fn main() { other(); }\n").expect("write");

    let refused = run(
        &reg,
        "edit",
        json!({"path": "main.rs", "edits": [{"hash": stale, "content": "fn main() {}"}]}),
    )
    .await
    .expect_err("a stale hash must be refused");
    assert!(refused.contains(&stale), "it names the hash: {refused}");
    assert!(
        refused.contains("changed since it was read"),
        "it says why: {refused}"
    );
    assert!(
        refused.contains("send one of these hashes"),
        "and hands back what to retry with: {refused}"
    );

    // the file is untouched.
    let written = std::fs::read_to_string(dir.path().join("main.rs")).expect("read back");
    assert_eq!(written, "fn main() { other(); }\n");
}

#[tokio::test]
async fn hashed_text_copied_into_old_still_edits() {
    // a model that pastes the whole `hhhhhh|line` back must not be punished for it.
    let dir = workspace();
    let reg = registry(dir.path());
    let rendered = run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");
    let line = rendered.lines().next().expect("a line").to_owned();

    run(
        &reg,
        "edit",
        json!({"path": "main.rs", "old": line, "new": "fn main() { run(); }"}),
    )
    .await
    .expect("the hash prefix is addressing, not content");

    let written = std::fs::read_to_string(dir.path().join("main.rs")).expect("read back");
    assert_eq!(written, "fn main() { run(); }\n");
}

#[tokio::test]
async fn an_edit_reports_the_change_as_a_diff_with_context() {
    // a byte count says something was written; a diff says what, and the lines around it
    // say whether it landed where it was meant to.
    let dir = workspace();
    std::fs::write(
        dir.path().join("main.rs"),
        "fn one() {}\nfn two() {}\nfn three() {}\nfn four() {}\nfn five() {}\n",
    )
    .expect("write");
    let reg = registry(dir.path());
    run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");

    let out = run(
        &reg,
        "edit",
        json!({"path": "main.rs", "old": "fn three() {}", "new": "fn three() { run(); }"}),
    )
    .await
    .expect("edit");

    assert!(out.contains("--- a/main.rs"), "a diff header: {out}");
    assert!(out.contains("+++ b/main.rs"), "{out}");
    assert!(out.contains("-fn three() {}"), "the line removed: {out}");
    assert!(out.contains("+fn three() { run(); }"), "and added: {out}");
    // context either side, so the change can be read in place.
    assert!(out.contains(" fn two() {}"), "a line before: {out}");
    assert!(out.contains(" fn four() {}"), "a line after: {out}");
}

#[tokio::test]
async fn a_refused_edit_hands_back_the_hashes_to_retry_with() {
    // the model is not left to work out what changed: the tool shows it, so the retry is
    // one call rather than a read and a guess.
    let dir = workspace();
    let reg = registry(dir.path());
    let rendered = run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");
    let stale = hash_for(&rendered, "fn main() {}");

    std::fs::write(dir.path().join("main.rs"), "fn main() { other(); }\n").expect("write");

    let refused = run(
        &reg,
        "edit",
        json!({"path": "main.rs", "edits": [{"hash": stale, "content": "x"}]}),
    )
    .await
    .expect_err("a stale hash is refused");

    let current = sa_core::hashline::hash_line("fn main() { other(); }");
    assert!(
        refused.contains(&current),
        "the current hash is returned: {refused}"
    );
    assert!(
        refused.contains("send one of these hashes"),
        "and it says what to do with it: {refused}"
    );
}

#[tokio::test]
async fn a_successful_edit_returns_the_hashes_it_wrote() {
    // so a follow-up edit needs no read of its own.
    let dir = workspace();
    let reg = registry(dir.path());
    let rendered = run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");
    let hash = hash_for(&rendered, "fn main() {}");

    let out = run(
        &reg,
        "edit",
        json!({"path": "main.rs", "edits": [{"hash": hash, "content": "fn main() { run(); }"}]}),
    )
    .await
    .expect("edit");

    let fresh = sa_core::hashline::hash_line("fn main() { run(); }");
    assert!(out.contains("hashes as written"), "{out}");
    assert!(out.contains(&fresh), "the new hash is returned: {out}");
}

#[tokio::test]
async fn an_edit_that_matches_nothing_points_at_where_the_text_went() {
    let dir = workspace();
    let reg = registry(dir.path());
    run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");

    // the first line of the quote is still there; the rest is not.
    let refused = run(
        &reg,
        "edit",
        json!({"path": "main.rs", "old": "fn main() {}\nfn gone() {}", "new": "x"}),
    )
    .await
    .expect_err("no match");

    assert!(
        refused.contains("edit by hash instead"),
        "it points at hashline editing: {refused}"
    );
    let hash = sa_core::hashline::hash_line("fn main() {}");
    assert!(refused.contains(&hash), "with the hash to use: {refused}");
}

#[tokio::test]
async fn a_read_returns_one_window_and_says_where_to_continue() {
    // a read is bounded so a long file is paid for a window at a time, and the footer is
    // what keeps a cut visible: an unseen cut is an edit made blind.
    let dir = workspace();
    let body = numbered(50);
    std::fs::write(dir.path().join("long.txt"), &body).expect("write");
    let reg = registry(dir.path());

    let window = run(
        &reg,
        "read",
        json!({"path": "long.txt", "offset": 10, "limit": 5, "hashline": false}),
    )
    .await
    .expect("read");

    assert!(window.contains("line 10"), "{window}");
    assert!(window.contains("line 14"), "{window}");
    assert!(
        !window.contains("line 9\n"),
        "the window starts at 10: {window}"
    );
    assert!(!window.contains("line 15"), "and stops at 14: {window}");
    assert!(
        window.contains("lines 10-14 of 50; continue with offset=15"),
        "the cut says where to continue: {window}"
    );
}

#[tokio::test]
async fn a_read_of_the_tail_says_nothing_about_continuing() {
    let dir = workspace();
    std::fs::write(dir.path().join("short.txt"), "one\ntwo\n").expect("write");
    let reg = registry(dir.path());
    let out = run(
        &reg,
        "read",
        json!({"path": "short.txt", "offset": 2, "hashline": false}),
    )
    .await
    .expect("read");
    assert_eq!(out, "two\n", "the tail is the whole answer");
}

#[tokio::test]
async fn a_read_past_the_end_says_so() {
    let dir = workspace();
    std::fs::write(dir.path().join("short.txt"), "one\ntwo\n").expect("write");
    let reg = registry(dir.path());
    let out = run(
        &reg,
        "read",
        json!({"path": "short.txt", "offset": 9, "hashline": false}),
    )
    .await
    .expect("read");
    assert!(out.contains("no lines at offset 9"), "{out}");
    assert!(out.contains("has 2"), "it says how long the file is: {out}");
}

#[tokio::test]
async fn a_long_file_is_capped_and_points_at_the_next_window() {
    let dir = workspace();
    let body = numbered(3000);
    std::fs::write(dir.path().join("huge.txt"), &body).expect("write");
    let reg = registry(dir.path());

    let out = run(&reg, "read", json!({"path": "huge.txt", "hashline": false}))
        .await
        .expect("read");
    assert!(out.contains("line 2000"), "the default window ends at 2000");
    assert!(!out.contains("line 2001"), "{out}");
    assert!(
        out.contains("continue with offset=2001"),
        "and names the next window: {out}"
    );
}

#[tokio::test]
async fn a_windowed_read_is_still_addressable() {
    // the window keeps the hashes, so an edit can name a line from it.
    let dir = workspace();
    let body = numbered(20);
    std::fs::write(dir.path().join("long.txt"), &body).expect("write");
    let reg = registry(dir.path());

    let window = run(
        &reg,
        "read",
        json!({"path": "long.txt", "offset": 5, "limit": 3}),
    )
    .await
    .expect("read");
    let hash = hash_for(&window, "line 6");

    run(
        &reg,
        "edit",
        json!({"path": "long.txt", "edits": [{"hash": hash, "content": "line six"}]}),
    )
    .await
    .expect("edit from a window");

    let written = std::fs::read_to_string(dir.path().join("long.txt")).expect("read back");
    assert!(written.contains("line six\n"), "{written}");
    assert!(
        written.contains("line 5\n"),
        "the rest is untouched: {written}"
    );
}

/// the whole point of asking a language server: a change comes back with what is wrong
/// with it, without the model having to ask.
#[tokio::test]
async fn an_edit_reports_what_the_language_server_says() {
    if !std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|dir| dir.join("pyright-langserver").is_file())
    }) {
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("pyproject.toml"),
        "[project]\nname = \"probe\"\n",
    )
    .expect("write");
    std::fs::write(
        dir.path().join("a.py"),
        "def shout(text: str) -> str:\n    return text\n\n\nshout(\"hi\")\n",
    )
    .expect("write");
    let mcp =
        std::sync::Arc::new(sa_core::mcp::Hub::connect(&sa_core::mcp::Config::default()).await);
    let lsp = std::sync::Arc::new(sa_core::lsp::Hub::new());
    let tools = ToolRegistry::with_hubs(dir.path().to_path_buf(), mcp, std::sync::Arc::clone(&lsp));
    let outcome = tools
        .execute(call(
            "edit",
            &json!({"path": "a.py", "old": "shout(\"hi\")", "new": "shout(41)"}),
        ))
        .await
        .expect("edit");
    lsp.shutdown().await;
    assert!(outcome.output.contains("edited a.py"), "{}", outcome.output);
    assert!(
        outcome.output.contains("cannot be assigned"),
        "the edit did not carry the finding: {}",
        outcome.output
    );
}

#[tokio::test]
async fn todo_renders_the_plan() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(
        &reg,
        "todo",
        json!({"items": [
            {"content": "read the registry", "status": "completed"},
            {"content": "add the tool", "status": "in_progress"},
            {"content": "write the test", "status": "pending"}
        ]}),
    )
    .await
    .expect("todo");
    assert!(out.contains("1. [x] read the registry"), "{out}");
    assert!(out.contains("2. [~] add the tool"), "{out}");
    assert!(out.contains("3. [ ] write the test"), "{out}");
    assert!(out.contains("1/3 done"), "{out}");
}

#[tokio::test]
async fn todo_clears_on_an_empty_list() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "todo", json!({"items": []})).await.expect("todo");
    assert_eq!(out, "no items");
}

#[tokio::test]
async fn todo_refuses_a_status_it_does_not_know() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(
        &reg,
        "todo",
        json!({"items": [{"content": "x", "status": "doing"}]}),
    )
    .await
    .expect_err("bad status");
    assert!(err.contains("doing"), "{err}");
    assert!(err.contains("in_progress"), "{err}");
}

#[tokio::test]
async fn todo_refuses_an_item_without_content() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(
        &reg,
        "todo",
        json!({"items": [{"content": "  ", "status": "pending"}]}),
    )
    .await
    .expect_err("empty content");
    assert!(err.contains("item 0 has no content"), "{err}");
}

#[tokio::test]
async fn todo_is_reachable_by_name_and_capped() {
    let dir = workspace();
    let reg = registry(dir.path());
    let too_many: Vec<serde_json::Value> = (0..=sa_core::tools::MAX_TODOS)
        .map(|i| json!({"content": format!("item {i}"), "status": "pending"}))
        .collect();
    let err = run(&reg, "todo", json!({"items": too_many}))
        .await
        .expect_err("over the cap");
    assert!(err.contains("at most"), "{err}");
}

/// a picture is not text. `read` hands the model the image itself, so a screenshot is
/// something it looks at rather than a utf-8 error.
#[tokio::test]
async fn read_returns_an_image_as_a_picture() {
    let dir = workspace();
    let reg = registry(dir.path());
    // a real png header, so the type is taken from the bytes and not from the name.
    let png: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    std::fs::write(dir.path().join("shot.png"), png).expect("write");

    let outcome = reg
        .execute(call("read", &json!({"path": "shot.png"})))
        .await
        .expect("read");

    assert_eq!(outcome.images.len(), 1, "the picture is the result");
    assert!(
        outcome.output.contains("shot.png") && outcome.output.contains("image/png"),
        "the text names the file and its type: {:?}",
        outcome.output
    );
    assert!(outcome.output.contains("KiB"), "{:?}", outcome.output);
}

/// the type comes from the bytes: a text file named `.png` is still text.
#[tokio::test]
async fn a_misnamed_text_file_is_still_text() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("notes.png"), "just prose\n").expect("write");

    let outcome = reg
        .execute(call("read", &json!({"path": "notes.png"})))
        .await
        .expect("read");

    assert!(outcome.images.is_empty(), "no picture here");
    assert!(
        outcome.output.contains("just prose"),
        "{:?}",
        outcome.output
    );
}

/// neither text nor a picture: say which, rather than reporting a decoding failure.
#[tokio::test]
async fn a_binary_that_is_neither_says_so() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("blob.bin"), [0xff, 0xfe, 0x00]).expect("write");

    let err = reg
        .execute(call("read", &json!({"path": "blob.bin"})))
        .await
        .expect_err("neither text nor an image");
    assert!(err.contains("neither text nor an image"), "{err}");
}

// ---- the tool teaches the call it wanted ----

#[tokio::test]
async fn a_misspelled_tool_is_named_with_the_one_that_was_meant() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(&reg, "raed", json!({"path": "main.rs"}))
        .await
        .expect_err("a typo is not a tool");
    assert!(err.contains("unknown tool"), "{err}");
    assert!(err.contains("did you mean `read`"), "{err}");
}

#[tokio::test]
async fn a_misspelled_argument_is_read_as_the_one_that_was_meant() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "read", json!({"file": "main.rs"}))
        .await
        .expect("the intent is unambiguous");
    assert!(out.contains("read `file` as `path`"), "{out}");
    assert!(out.contains("fn main"), "{out}");
}

#[tokio::test]
async fn a_missing_argument_is_named_with_what_the_tool_expects() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(&reg, "read", json!({})).await.expect_err("no path");
    assert!(err.contains("missing argument: path"), "{err}");
    assert!(err.contains("read("), "the signature is missing: {err}");
    assert!(
        err.contains("path: string"),
        "the argument is not described: {err}"
    );
}

#[tokio::test]
async fn an_argument_of_the_wrong_type_says_which_and_what() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(&reg, "read", json!({"path": 7}))
        .await
        .expect_err("a number is not a path");
    assert!(err.contains("`path` must be string"), "{err}");
}

// ---- one edit tool, three ways to address a line ----

#[tokio::test]
async fn an_edit_can_be_addressed_by_line() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("note.txt"), "one\ntwo\nthree\n").expect("write");
    let out = run(
        &reg,
        "edit",
        json!({"path": "note.txt", "mode": "line", "edits": [{"line": 2, "content": "TWO"}]}),
    )
    .await
    .expect("edit");
    assert!(out.contains("TWO"), "{out}");
    let body = std::fs::read_to_string(dir.path().join("note.txt")).expect("read");
    assert_eq!(body, "one\nTWO\nthree\n");
}

#[tokio::test]
async fn an_edit_can_be_addressed_by_text() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("note.txt"), "one\ntwo\n").expect("write");
    run(
        &reg,
        "edit",
        json!({"path": "note.txt", "mode": "string", "old": "two", "new": "2"}),
    )
    .await
    .expect("edit");
    let body = std::fs::read_to_string(dir.path().join("note.txt")).expect("read");
    assert_eq!(body, "one\n2\n");
}

#[tokio::test]
async fn a_mode_that_contradicts_the_shape_is_named() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("note.txt"), "one\n").expect("write");
    let err = run(
        &reg,
        "edit",
        json!({"path": "note.txt", "mode": "string", "edits": [{"line": 1, "content": "x"}]}),
    )
    .await
    .expect_err("a contradiction is not an edit");
    assert!(err.contains("mode `string`"), "{err}");
}

#[tokio::test]
async fn a_mode_that_is_not_one_is_listed() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("note.txt"), "one\n").expect("write");
    let err = run(
        &reg,
        "edit",
        json!({"path": "note.txt", "mode": "guess", "edits": []}),
    )
    .await
    .expect_err("not a mode");
    assert!(err.contains("hash, line, string"), "{err}");
}

// ---- search and read take the scope they are given ----

#[tokio::test]
async fn grep_narrows_to_a_glob() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("src/other.txt"), "hello\n").expect("write");
    let out = run(
        &reg,
        "grep",
        json!({"pattern": "hello", "glob": ["**/*.rs"]}),
    )
    .await
    .expect("grep");
    assert!(!out.contains("other.txt"), "the glob did not narrow: {out}");
    assert!(out.contains("lib.rs"), "the scoped file is missing: {out}");
}

#[tokio::test]
async fn grep_scopes_to_a_path() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("outside.txt"), "needle\n").expect("write");
    let out = run(&reg, "grep", json!({"pattern": "needle", "path": "src"}))
        .await
        .expect("grep");
    assert!(
        !out.contains("outside.txt"),
        "the scope did not hold: {out}"
    );
}

#[tokio::test]
async fn read_takes_a_range_in_the_path() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("lines.txt"), "a\nb\nc\nd\n").expect("write");
    let out = run(&reg, "read", json!({"path": "lines.txt:2-3"}))
        .await
        .expect("read");
    assert!(out.contains("|b"), "{out}");
    assert!(out.contains("|c"), "{out}");
    assert!(!out.contains("|d"), "the range did not stop: {out}");
}

#[tokio::test]
async fn read_takes_the_tail_of_a_file() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("lines.txt"), "a\nb\nc\nd\n").expect("write");
    let out = run(&reg, "read", json!({"path": "lines.txt:-2"}))
        .await
        .expect("read");
    assert!(out.contains("|c") && out.contains("|d"), "{out}");
    assert!(!out.contains("|a"), "the tail is not a tail: {out}");
}

#[tokio::test]
async fn read_lists_a_directory() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "read", json!({"path": "src"}))
        .await
        .expect("read");
    assert!(out.contains("lib.rs"), "{out}");
}

// ---- a cut result is said out loud, and a cut hash is still an address ----

#[tokio::test]
async fn a_search_that_stopped_says_so() {
    let dir = workspace();
    let reg = registry(dir.path());
    let body = (0..600).fold(String::new(), |mut out, n| {
        use std::fmt::Write as _;
        let _ = writeln!(out, "needle {n}");
        out
    });
    std::fs::write(dir.path().join("many.txt"), body).expect("write");
    let out = run(&reg, "grep", json!({"pattern": "needle"}))
        .await
        .expect("grep");
    assert!(
        out.contains("stopped at"),
        "a stopped list reads as a complete one: {out}"
    );
}

#[tokio::test]
async fn an_edit_accepts_a_cut_hash() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("note.txt"), "alpha\nbeta\n").expect("write");
    let read = run(&reg, "read", json!({"path": "note.txt"}))
        .await
        .expect("read");
    let hash = read
        .lines()
        .nth(1)
        .and_then(|line| line.split('|').next())
        .expect("a hash on the second line");
    let short = hash.get(..4).expect("four characters");
    run(
        &reg,
        "edit",
        json!({"path": "note.txt", "edits": [{"hash": short, "content": "BETA"}]}),
    )
    .await
    .expect("a cut hash still names the line");
    let body = std::fs::read_to_string(dir.path().join("note.txt")).expect("read");
    assert_eq!(body, "alpha\nBETA\n");
}

#[tokio::test]
async fn a_write_leaves_no_temporary_behind() {
    let dir = workspace();
    let reg = registry(dir.path());
    run(&reg, "write", json!({"path": "new.txt", "content": "x\n"}))
        .await
        .expect("write");
    let names: Vec<String> = std::fs::read_dir(dir.path())
        .expect("dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names.iter().any(|name| name.contains(".tmp")),
        "a temporary was left behind: {names:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("new.txt")).expect("read"),
        "x\n"
    );
}
