//! tool execution against a real filesystem, through the rig-tools built-ins and the
//! sa-specific additions.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]

use sa_core::agent::ToolExecutor;
use sa_core::llm::ToolCall;
use sa_core::tools::ToolRegistry;
use serde_json::json;

fn registry(workspace: &std::path::Path) -> ToolRegistry {
    ToolRegistry::new(workspace.to_path_buf())
}

fn call(name: &str, args: &serde_json::Value) -> ToolCall {
    ToolCall::new("c1".to_owned(), name.to_owned(), args.to_string())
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
    let out = run(&reg, "read", json!({"path": "main.rs"}))
        .await
        .expect("read");
    assert_eq!(out, "fn main() {}\n");
}

#[tokio::test]
async fn write_creates_a_file_and_reports_it() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(
        &reg,
        "write",
        json!({"path": "note.txt", "content": "five\n"}),
    )
    .await
    .expect("write");
    assert!(out.contains("Created note.txt"), "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("note.txt")).expect("read"),
        "five\n"
    );
}

#[tokio::test]
async fn write_creates_missing_parent_directories() {
    let dir = workspace();
    let reg = registry(dir.path());
    run(
        &reg,
        "write",
        json!({"path": "deep/nested/file.txt", "content": "x\n"}),
    )
    .await
    .expect("write");
    assert!(dir.path().join("deep/nested/file.txt").exists());
}

#[tokio::test]
async fn edit_replaces_one_occurrence() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(
        &reg,
        "edit",
        json!({"path": "main.rs", "edits": [{"old_text": "main", "new_text": "run"}]}),
    )
    .await
    .expect("edit");
    assert!(out.contains("Edited main.rs"), "{out}");
    let body = std::fs::read_to_string(dir.path().join("main.rs")).expect("read");
    assert_eq!(body, "fn run() {}\n");
}

#[tokio::test]
async fn edit_refuses_text_that_is_not_there() {
    let dir = workspace();
    let reg = registry(dir.path());
    let err = run(
        &reg,
        "edit",
        json!({"path": "main.rs", "edits": [{"old_text": "nope", "new_text": "x"}]}),
    )
    .await
    .expect_err("no match");
    assert!(err.contains("was not found"), "{err}");
}

#[tokio::test]
async fn delete_removes_a_file() {
    let dir = workspace();
    let reg = registry(dir.path());
    run(&reg, "delete", json!({"path": "main.rs"}))
        .await
        .expect("delete");
    assert!(!dir.path().join("main.rs").exists());
}

#[tokio::test]
async fn move_renames_a_file() {
    let dir = workspace();
    let reg = registry(dir.path());
    run(&reg, "move", json!({"from": "main.rs", "to": "other.rs"}))
        .await
        .expect("move");
    assert!(!dir.path().join("main.rs").exists());
    assert!(dir.path().join("other.rs").exists());
}

#[tokio::test]
async fn list_walks_the_workspace() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "list", json!({})).await.expect("list");
    assert!(out.contains("main.rs"), "{out}");
    assert!(out.contains("src/lib.rs"), "{out}");
}

#[tokio::test]
async fn search_returns_matching_lines() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "search", json!({"pattern": "hello"}))
        .await
        .expect("search");
    assert!(out.contains("src/lib.rs:1"), "{out}");
    assert!(out.contains("pub fn hello"), "{out}");
}

#[tokio::test]
async fn shell_runs_a_command() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "shell", json!({"command": "echo hi"}))
        .await
        .expect("shell");
    assert!(out.contains("hi"), "unexpected output: {out}");
    assert!(out.contains("[exit code 0]"), "{out}");
}

#[tokio::test]
async fn shell_reports_the_exit_code_structurally() {
    let dir = workspace();
    let reg = registry(dir.path());
    let outcome = reg
        .execute(call("shell", &json!({"command": "exit 3"})))
        .await
        .expect("shell");
    assert_eq!(outcome.exit_code, Some(3), "the exit code must be reported");
}

#[tokio::test]
async fn shell_merges_stdout_and_stderr() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "shell", json!({"command": "echo out; echo err 1>&2"}))
        .await
        .expect("shell");
    assert!(out.contains("out"), "{out}");
    assert!(out.contains("err"), "{out}");
}

#[tokio::test]
async fn shell_reports_a_non_zero_exit_as_a_result_not_a_failure() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "shell", json!({"command": "git status"})).await;
    // git status in a non-repo exits non-zero; that is a result, not a tool error
    assert!(out.is_ok(), "{out:?}");
}

#[tokio::test]
async fn read_refuses_a_path_outside_the_workspace() {
    let dir = workspace();
    let outside = tempfile::tempdir().expect("tempdir");
    let path = outside.path().join("elsewhere.txt");
    std::fs::write(&path, "beyond\n").expect("write");
    let reg = registry(dir.path());
    let err = run(&reg, "read", json!({"path": path.to_str().expect("utf8")}))
        .await
        .expect_err("a path outside the workspace is refused");
    assert!(err.contains("outside"), "{err}");
}

#[tokio::test]
async fn write_refuses_a_path_outside_the_workspace() {
    let dir = workspace();
    let outside = tempfile::tempdir().expect("tempdir");
    let path = outside.path().join("elsewhere.txt");
    let reg = registry(dir.path());
    let err = run(
        &reg,
        "write",
        json!({"path": path.to_str().expect("utf8"), "content": "beyond\n"}),
    )
    .await
    .expect_err("a path outside the workspace is refused");
    assert!(err.contains("outside"), "{err}");
    assert!(!path.exists(), "nothing is written outside the workspace");
}

#[tokio::test]
async fn shell_runs_in_the_workspace() {
    let dir = workspace();
    let reg = registry(dir.path());
    let out = run(&reg, "shell", json!({"command": "pwd"}))
        .await
        .expect("shell");
    let expected: std::path::PathBuf = std::fs::canonicalize(dir.path()).expect("canonical");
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
async fn shell_inherits_the_environment_it_was_started_with() {
    let dir = workspace();
    let reg = registry(dir.path());
    let inherited = std::env::var("PATH").expect("PATH in the test process");

    let out = reg
        .execute(call("shell", &json!({"command": "printf '%s' \"$PATH\""})))
        .await
        .expect("shell");

    assert!(
        out.output.contains(inherited.trim()),
        "a command must see the daemon's PATH, not one rebuilt for it: {}",
        out.output
    );
}

#[tokio::test]
async fn shell_inherits_variables_beyond_path() {
    let dir = workspace();
    let reg = registry(dir.path());
    let expected = std::env::var("HOME").expect("HOME in the test process");

    let out = reg
        .execute(call("shell", &json!({"command": "printf '%s' \"$HOME\""})))
        .await
        .expect("shell");

    assert!(out.output.contains(expected.trim()), "{}", out.output);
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
    let hits = run(&registry, "search", json!({"pattern": "needle"}))
        .await
        .expect("search");

    assert!(hits.contains("kept.rs"), "the source is searched: {hits}");
    assert!(
        !hits.contains("build/generated.rs"),
        "ignored build output is not searched: {hits}"
    );
    assert!(
        !hits.contains(".git/"),
        "the git directory is not searched: {hits}"
    );

    let found = run(&registry, "list", json!({"glob": "*.rs"}))
        .await
        .expect("list");
    assert!(
        !found.contains("generated"),
        "a list does not report an ignored file: {found}"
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
            call("shell", &json!({"command": "echo one; echo two"})),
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
        writeln!(body, "line {n}").unwrap_or(());
    }
    body
}

#[tokio::test]
async fn a_read_returns_one_window_and_says_where_to_continue() {
    let dir = workspace();
    let body = numbered(50);
    std::fs::write(dir.path().join("long.txt"), &body).expect("write");
    let reg = registry(dir.path());

    let window = run(
        &reg,
        "read",
        json!({"path": "long.txt", "offset": 10, "limit": 5}),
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
        window.contains("36 more lines; read on with offset 15"),
        "the cut says where to continue: {window}"
    );
}

#[tokio::test]
async fn a_read_of_the_tail_says_nothing_about_continuing() {
    let dir = workspace();
    std::fs::write(dir.path().join("short.txt"), "one\ntwo\n").expect("write");
    let reg = registry(dir.path());
    let out = run(&reg, "read", json!({"path": "short.txt", "offset": 2}))
        .await
        .expect("read");
    assert_eq!(out, "two\n", "the tail is the whole answer");
}

#[tokio::test]
async fn a_read_past_the_end_says_so() {
    let dir = workspace();
    std::fs::write(dir.path().join("short.txt"), "one\ntwo\n").expect("write");
    let reg = registry(dir.path());
    let out = run(&reg, "read", json!({"path": "short.txt", "offset": 9}))
        .await
        .expect("read");
    assert!(out.contains("past the end"), "{out}");
    assert!(out.contains("has 2 lines"), "it says how long: {out}");
}

#[tokio::test]
async fn a_long_file_is_capped_and_points_at_the_next_window() {
    let dir = workspace();
    let body = numbered(3000);
    std::fs::write(dir.path().join("huge.txt"), &body).expect("write");
    let reg = registry(dir.path());

    let out = run(&reg, "read", json!({"path": "huge.txt"}))
        .await
        .expect("read");
    assert!(out.contains("line 2000"), "the default window ends at 2000");
    assert!(!out.contains("line 2001"), "{out}");
    assert!(
        out.contains("offset 2001"),
        "and names the next window: {out}"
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
    assert_eq!(outcome.images[0].media_type, "image/png");
    assert!(
        outcome.output.contains("shot.png") && outcome.output.contains("PNG image"),
        "the text names the file and its type: {:?}",
        outcome.output
    );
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
    assert!(err.contains("not a text file"), "{err}");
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
    assert!(err.contains("path: expected a string"), "{err}");
}

// ---- search and read take the scope they are given ----

#[tokio::test]
async fn search_narrows_to_a_glob() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("src/other.txt"), "hello\n").expect("write");
    let out = run(
        &reg,
        "search",
        json!({"pattern": "hello", "glob": "**/*.rs"}),
    )
    .await
    .expect("search");
    assert!(!out.contains("other.txt"), "the glob did not narrow: {out}");
    assert!(out.contains("lib.rs"), "the scoped file is missing: {out}");
}

#[tokio::test]
async fn search_scopes_to_a_path() {
    let dir = workspace();
    let reg = registry(dir.path());
    std::fs::write(dir.path().join("outside.txt"), "needle\n").expect("write");
    let out = run(&reg, "search", json!({"pattern": "needle", "path": "src"}))
        .await
        .expect("search");
    assert!(
        !out.contains("outside.txt"),
        "the scope did not hold: {out}"
    );
}

// ---- a cut result is said out loud ----

#[tokio::test]
async fn a_search_that_stopped_says_so() {
    let dir = workspace();
    let reg = registry(dir.path());
    let body = (0..300).fold(String::new(), |mut out, n| {
        use std::fmt::Write as _;
        writeln!(out, "needle {n}").unwrap_or(());
        out
    });
    std::fs::write(dir.path().join("many.txt"), body).expect("write");
    let out = run(&reg, "search", json!({"pattern": "needle"}))
        .await
        .expect("search");
    assert!(
        out.contains("stopped at"),
        "a stopped list reads as a complete one: {out}"
    );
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
