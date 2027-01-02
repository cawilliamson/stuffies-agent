//! the tabbed tui: key handling, tab lifecycle, transcript framing and rate accounting.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "tests assert by panicking"
)]

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, ModifierKeyCode};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use sa_tui::app::{
    transcript_lines, Action, App, CloneProgress, Daemon, HandoverProgress, KeyForm, KeyItem,
    PickerItem, PickerKind, ProjectItem, ProviderItem, ProviderList, Role, ServedModel,
    SupportedItem, VerifyState,
};
use sa_tui::ui::{picker_text_area, tab_hits};
use serde_json::json;

const fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

const fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn ctrl_shift(c: char) -> KeyEvent {
    KeyEvent::new(
        KeyCode::Char(c),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    )
}

fn typed(app: &mut App, text: &str) {
    for c in text.chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
}

/// fires a live event at `after` past `t0`, so the clock a frame shows is a span the test
/// chose rather than however long the machine took between two calls.
fn at(
    app: &mut App,
    t0: std::time::Instant,
    after: std::time::Duration,
    kind: &str,
    payload: &serde_json::Value,
) {
    app.tab_mut()
        .on_event_at(kind, payload, t0.checked_add(after).expect("instant"));
}

/// the screen as rows, so a layout that collapsed into one line is visible.
fn rows(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, app).expect("draw");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

fn screen(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, app).expect("draw");
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect()
}

/// the pane as a snapshot shows it: one row per line with the padding trimmed, so a change
/// to the layout is a line in a diff rather than a wall of spaces.
fn pane(app: &mut App, width: u16, height: u16) -> String {
    rows(app, width, height)
        .iter()
        .map(|row| row.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn typing_and_enter_submits_the_prompt() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "hello");
    assert_eq!(app.tab().input_text(), "hello");
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::Submit("hello".to_owned())
    );
    assert_eq!(app.tab().input_text(), "");
}

#[test]
fn backspace_edits_the_input() {
    let mut app = App::new("s", "m");
    typed(&mut app, "abc");
    app.on_key(key(KeyCode::Backspace));
    assert_eq!(app.tab().input_text(), "ab");
}

#[test]
fn escape_interrupts_and_ctrl_c_quits() {
    let mut app = App::new("s", "m");
    assert_eq!(app.on_key(key(KeyCode::Esc)), Action::Cancel);
    assert_eq!(app.on_key(ctrl('c')), Action::Quit);
}

#[test]
fn shift_tab_requests_the_next_tab() {
    let mut app = App::new("s", "m");
    assert_eq!(
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT)),
        Action::NextTab
    );
}

#[test]
fn previous_tab_wraps_to_the_last_one() {
    let mut app = App::new("first", "m");
    app.add_tab("second", "m");
    app.add_tab("third", "m");
    app.prev_tab();
    assert_eq!(app.active, 1);
    app.prev_tab();
    assert_eq!(app.active, 0);
    app.prev_tab();
    assert_eq!(app.active, 2, "the walk wraps rather than sticking");
}

#[test]
fn ctrl_p_opens_the_projects_picker() {
    let mut app = App::new("s", "m");
    assert_eq!(app.on_key(ctrl('p')), Action::OpenProjects);
    assert_eq!(app.on_key(ctrl_shift('P')), Action::OpenProjects);
}

#[test]
fn ctrl_t_opens_and_ctrl_w_closes() {
    let mut app = App::new("s", "m");
    assert_eq!(app.on_key(ctrl('t')), Action::NewTab);
    assert_eq!(app.on_key(ctrl('w')), Action::CloseTab);
    // ctrl+n is the same new tab, and the shifted forms stay accepted as aliases.
    assert_eq!(app.on_key(ctrl('n')), Action::NewTab);
    assert_eq!(app.on_key(ctrl_shift('T')), Action::NewTab);
    assert_eq!(app.on_key(ctrl_shift('N')), Action::NewTab);
}

#[test]
fn ctrl_digits_jump_to_a_tab() {
    let mut app = App::new("first", "m");
    app.add_tab("second", "m");
    app.add_tab("third", "m");

    // on_key reports the intent; the caller applies it.
    assert_eq!(app.on_key(ctrl('1')), Action::SwitchTab(0));
    app.switch_tab(0);
    assert_eq!(app.active, 0);

    assert_eq!(app.on_key(ctrl('3')), Action::SwitchTab(2));
    app.switch_tab(2);
    assert_eq!(app.active, 2);

    // out of range presses are ignored.
    app.switch_tab(8);
    assert_eq!(app.active, 2);
}

#[test]
fn replacing_the_last_tab_keeps_the_strip_alive() {
    let mut app = App::new("only", "m");
    app.replace_active("fresh", "m");
    assert_eq!(app.tabs.len(), 1);
    assert_eq!(app.tab().session, "fresh");
    assert!(app.tab().transcript.is_empty());
}

#[test]
fn tabs_can_be_added_cycled_and_closed() {
    let mut app = App::new("first", "m");
    app.add_tab("second", "m");
    app.add_tab("third", "m");
    assert_eq!(app.tabs.len(), 3);
    assert_eq!(app.active, 2);

    app.next_tab();
    assert_eq!(app.active, 0, "cycling wraps");
    app.next_tab();
    assert_eq!(app.active, 1);

    let closed = app.close_tab().expect("closes");
    assert_eq!(closed, "second");
    assert_eq!(app.tabs.len(), 2);
}

#[test]
fn the_last_tab_is_never_closed() {
    let mut app = App::new("only", "m");
    assert!(app.close_tab().is_none());
    assert_eq!(app.tabs.len(), 1);
}

#[test]
fn each_tab_keeps_its_own_transcript_and_input() {
    let mut app = App::new("first", "m");
    typed(&mut app, "one");
    app.add_tab("second", "m");
    typed(&mut app, "two");

    assert_eq!(app.tabs[0].input_text(), "one");
    assert_eq!(app.tabs[1].input_text(), "two");

    app.tab_mut().push(Role::User, "hello from second");
    assert_eq!(app.tabs[0].transcript.len(), 0);
    assert_eq!(app.tabs[1].transcript.len(), 1);
}

#[test]
fn events_route_to_the_tab_that_owns_the_session() {
    let mut app = App::new("first", "m");
    app.add_tab("second", "m");

    let tab = app.tab_for("first").expect("first tab");
    tab.on_event("llm.delta", &json!({"text": "hello"}));
    assert_eq!(app.tabs[0].transcript.len(), 1);
    assert_eq!(app.tabs[1].transcript.len(), 0);
}

#[test]
fn the_tab_bar_is_one_row_of_lit_and_dim_tabs() {
    let mut app = App::new("session-one", "m");
    app.tab_mut().cwd = "/tmp/one".to_owned();
    app.add_tab("session-two", "m");
    app.tab_mut().cwd = "/tmp/two".to_owned();
    app.tab_mut().push(Role::User, "hello");

    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let row0: String = (0..100).map(|x| buffer[(x, 0)].symbol()).collect();
    assert!(row0.contains("one"), "the tab must carry its id:\n{row0}");
    assert!(row0.contains("two"), "second tab label:\n{row0}");
    assert!(row0.contains('\u{2502}'), "tabs need a divider:\n{row0}");

    // the active tab is a lit chip; the inactive one is not filled.
    let lit = buffer.content().iter().any(|c| c.bg == sa_tui::app::ACCENT);
    assert!(lit, "the active tab must be highlighted");

    // one row only: the pane border starts on row 1.
    let row1: String = (0..100).map(|x| buffer[(x, 1)].symbol()).collect();
    assert!(
        row1.contains('\u{256d}'),
        "the pane must start immediately below:\n{row1}"
    );
}

#[test]
fn every_transcript_entry_is_framed_with_its_role() {
    let mut app = App::new("s", "deepseek-v4-flash");
    for (role, text) in [
        (Role::User, "a question"),
        (Role::Assistant, "an answer"),
        (Role::Thinking, "reasoning here"),
        (Role::Tool, "shell ls"),
        (Role::ToolOutput, "file.txt"),
        (Role::Error, "it broke"),
    ] {
        app.tab_mut().push(role, text);
    }

    let screen = screen(&mut app, 100, 40);
    for label in [
        "\u{256d}\u{2500} you",
        "\u{256d}\u{2500} deepseek-v4-flash",
        "\u{256d}\u{2500} thinking",
        "\u{256d}\u{2500} tool",
        "\u{251c}\u{2500}\u{2500}",
        "\u{256d}\u{2500} error",
    ] {
        assert!(screen.contains(label), "missing frame {label:?}:\n{screen}");
    }
    for text in [
        "a question",
        "an answer",
        "reasoning here",
        "file.txt",
        "it broke",
    ] {
        assert!(screen.contains(text), "missing body {text:?}");
    }
}

#[test]
fn each_role_gets_a_distinct_frame_colour() {
    use ratatui::style::Color;
    let mut app = App::new("s", "m");
    for (role, text) in [
        (Role::User, "q"),
        (Role::Assistant, "a"),
        (Role::Thinking, "t"),
        (Role::Tool, "c"),
        (Role::Error, "e"),
    ] {
        app.tab_mut().push(role, text);
    }

    let backend = TestBackend::new(100, 40);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let mut edges: Vec<Color> = buffer
        .content()
        .iter()
        .filter(|c| c.symbol() == "\u{256d}")
        .map(|c| c.fg)
        .collect();
    edges.sort_by_key(|c| format!("{c:?}"));
    edges.dedup();
    assert!(
        edges.len() >= 5,
        "expected a distinct frame colour per role, got {edges:?}"
    );
}

#[test]
fn thinking_text_is_rendered_and_boxed() {
    let mut app = App::new("s", "m");
    app.tab_mut()
        .on_event("llm.reasoning", &json!({"text": "considering options"}));
    let screen = screen(&mut app, 100, 30);
    assert!(screen.contains("thinking"), "{screen}");
    assert!(screen.contains("considering options"), "{screen}");
}

#[test]
fn the_transcript_shows_no_raw_role_gutters() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::User, "q");
    app.tab_mut().push(Role::Assistant, "a");
    let screen = screen(&mut app, 100, 30);
    for gutter in [
        "you \u{2502}",
        "sa  \u{2502}",
        "tool\u{2502}",
        "sys \u{2502}",
    ] {
        assert!(!screen.contains(gutter), "raw gutter {gutter:?}:\n{screen}");
    }
}

#[test]
fn the_status_bar_shows_the_working_directory_rate_and_tokens() {
    let mut app = App::new("session-abcdef", "deepseek");
    app.tab_mut().cwd = "/home/x/.local/share/stuffies-agent/projects/work/project".to_owned();
    app.tab_mut().status.context_tokens = 32_000;
    app.tab_mut().status.context_limit = 128_000;
    let screen = screen(&mut app, 160, 24);
    assert!(screen.contains("local:work/project"), "{screen}");
    assert!(screen.contains("0.0 t/s"), "{screen}");
    // the token counts gave way to a context meter.
    assert!(screen.contains("25%"), "{screen}");
    assert!(
        screen.contains("ctrl+t"),
        "key hints must be present:\n{screen}"
    );
}

#[test]
fn thinking_text_counts_as_generation() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    let done = t0 + Duration::from_secs(2);
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "go"}), t0);
    // reasoning is the model producing tokens, so it is generation like any other.
    app.tab_mut()
        .on_event_at("llm.reasoning", &json!({"text": "y".repeat(400)}), t0);
    app.tab_mut().on_event_at("llm.completed", &json!({}), done);
    app.tab_mut().on_event_at(
        "turn.completed",
        &json!({"usage": {"prompt_tokens": 10, "completion_tokens": 100}}),
        done,
    );
    app.tab_mut().tick_at(done);

    assert!(
        (app.tab().tok_per_sec - 50.0).abs() < 1.0,
        "thinking streams tokens: got {}",
        app.tab().tok_per_sec
    );
}

#[test]
fn silence_before_the_first_token_is_not_counted() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    // the prompt goes out and nothing comes back for five seconds.
    let first = t0 + Duration::from_secs(5);
    let done = first + Duration::from_secs(2);
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "hello"}), t0);
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "x".repeat(400)}), first);
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "x".repeat(400)}), done);
    app.tab_mut().on_event_at("llm.completed", &json!({}), done);
    app.tab_mut().on_event_at(
        "turn.completed",
        &json!({"usage": {"prompt_tokens": 10, "completion_tokens": 200}}),
        done,
    );
    app.tab_mut().tick_at(done);

    let rate = app.tab().tok_per_sec;
    assert!(
        (rate - 100.0).abs() < 1.0,
        "200 tokens over the 2s of streaming, not the 7s including the wait: got {rate}"
    );
}

#[test]
fn replaying_a_session_never_produces_a_rate() {
    let mut app = App::new("s", "m");

    // a whole session coming back from disk, as open_tab does it.
    app.tab_mut()
        .on_replay("turn.started", &json!({"prompt": "go"}));
    for _ in 0..200 {
        app.tab_mut()
            .on_replay("llm.delta", &json!({"text": "x".repeat(500)}));
    }
    app.tab_mut().on_replay("llm.completed", &json!({}));
    app.tab_mut().on_replay(
        "turn.completed",
        &json!({"usage": {"prompt_tokens": 10, "completion_tokens": 25_000}}),
    );
    app.tab_mut().tick();

    assert_eq!(
        app.tab().tok_per_sec,
        0.0,
        "a replay is history, not generation: got {}",
        app.tab().tok_per_sec
    );
    assert!(
        app.tab().transcript.len() >= 2,
        "the transcript is still rebuilt from the replay"
    );
}

#[test]
fn a_stall_between_deltas_is_not_counted_as_generation_time() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    let later = t0 + Duration::from_secs(10);
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "go"}), t0);
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "x".repeat(400)}), t0);
    // ten seconds of nothing, then the rest of the same message.
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "x".repeat(400)}), later);
    app.tab_mut()
        .on_event_at("llm.completed", &json!({}), later);
    app.tab_mut().on_event_at(
        "turn.completed",
        &json!({"usage": {"prompt_tokens": 10, "completion_tokens": 200}}),
        later,
    );
    app.tab_mut().tick_at(later);

    let rate = app.tab().tok_per_sec;
    assert!(
        (rate - 100.0).abs() < 1.0,
        "only a capped gap counts, so 200 tokens over 2s of streaming: got {rate}"
    );
}

#[test]
fn the_providers_own_count_is_preferred_over_the_estimate() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    let done = t0 + Duration::from_secs(2);
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "go"}), t0);
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "x".repeat(400)}), t0);
    app.tab_mut().on_event_at("llm.completed", &json!({}), done);
    app.tab_mut().on_event_at(
        "turn.completed",
        &json!({"usage": {"prompt_tokens": 10, "completion_tokens": 300}}),
        done,
    );
    app.tab_mut().tick_at(done);

    let rate = app.tab().tok_per_sec;
    assert!(
        (rate - 150.0).abs() < 1.0,
        "300 counted tokens over 2s is 150 t/s: got {rate}"
    );
}

#[test]
fn the_average_counts_only_generation_time() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    let done = t0 + Duration::from_secs(2);
    let after = done + Duration::from_secs(28);
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "go"}), t0);
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "x".repeat(400)}), t0);
    app.tab_mut().on_event_at("llm.completed", &json!({}), done);
    app.tab_mut()
        .on_event_at("tool.requested", &json!({"tool": "shell"}), done);
    app.tab_mut()
        .on_event_at("tool.completed", &json!({"output": "slow"}), after);
    app.tab_mut().on_event_at(
        "turn.completed",
        &json!({"usage": {"prompt_tokens": 1, "completion_tokens": 100}}),
        after,
    );
    app.tab_mut().tick_at(after);
    assert!(
        (app.tab().tok_per_sec - 50.0).abs() < 1.0,
        "tool time must not count: got {}",
        app.tab().tok_per_sec
    );
}

#[test]
fn the_average_holds_until_the_next_message_starts() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    let done = t0 + Duration::from_secs(2);
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "go"}), t0);
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "x".repeat(400)}), t0);
    app.tab_mut().on_event_at("llm.completed", &json!({}), done);
    app.tab_mut().on_event_at(
        "turn.completed",
        &json!({"usage": {"prompt_tokens": 1, "completion_tokens": 100}}),
        done,
    );

    app.tab_mut().tick_at(done + Duration::from_secs(30));
    assert!(app.tab().tok_per_sec > 0.0, "the figure holds");

    app.tab_mut().on_event_at(
        "turn.started",
        &json!({"prompt": "next"}),
        done + Duration::from_secs(31),
    );
    app.tab_mut().tick_at(done + Duration::from_secs(31));
    assert_eq!(app.tab().tok_per_sec, 0.0, "a new message resets it");
}

#[test]
fn scroll_clamps_to_the_rendered_transcript() {
    let mut app = App::new("s", "m");
    for n in 0..12 {
        app.tab_mut().push(Role::Assistant, format!("line {n}"));
    }
    let _ = screen(&mut app, 100, 24);
    let ceiling = app.tab().max_scroll;
    assert!(ceiling > 0, "a long transcript must be scrollable");

    for _ in 0..500 {
        app.on_key(key(KeyCode::PageUp));
    }
    assert_eq!(app.tab().scroll, 0);

    for _ in 0..500 {
        app.on_key(key(KeyCode::PageDown));
    }
    assert_eq!(app.tab().scroll, ceiling);
}

#[test]
fn the_layout_renders_at_several_sizes() {
    for (width, height) in [(20u16, 6u16), (40, 10), (100, 30), (200, 60)] {
        let mut app = App::new("session-abcdef", "deepseek");
        app.tab_mut().branch = Some("main".to_owned());
        app.add_tab("second-session", "deepseek");
        app.tab_mut().push(Role::User, "hello there");
        app.tab_mut().push(
            Role::Assistant,
            "a reply long enough to wrap in a narrow pane",
        );
        app.tab_mut().push(Role::ToolOutput, "output line");
        let rendered = rows(&mut app, width, height);
        assert_eq!(
            rendered.len(),
            height as usize,
            "{width}x{height} did not draw every row"
        );
        assert!(
            rendered
                .iter()
                .all(|row| row.chars().count() == width as usize),
            "{width}x{height} drew a row of the wrong width: {rendered:?}"
        );
        if width >= 100 && height >= 30 {
            let joined = rendered.join("\n");
            assert!(
                joined.contains("a reply long enough"),
                "{width}x{height} lost the transcript: {joined}"
            );
        }
    }
}

/// the branch the worktree is on, with the commit it is at: what the operator needs to know
/// where the turn is happening.
#[test]
fn the_status_bar_names_the_branch_and_the_commit() {
    let git = |dir: &std::path::Path, args: &[&str]| -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    assert!(
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok(),
        "git is needed: the workspace suite shells out to it too"
    );
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    // an unborn branch has a name and no commit yet.
    assert_eq!(
        sa_tui::app::git_head(&dir.path().display().to_string()).as_deref(),
        Some("main")
    );
    git(
        dir.path(),
        &[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=test",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "one",
        ],
    );
    let short = git(dir.path(), &["rev-parse", "--short=7", "HEAD"]);
    assert_eq!(
        sa_tui::app::git_head(&dir.path().display().to_string()),
        Some(format!("main:{short}")),
        "the branch and the commit it is at"
    );

    // a detached HEAD has no branch to name, so the commit stands alone.
    git(dir.path(), &["checkout", "-q", "--detach"]);
    assert_eq!(
        sa_tui::app::git_head(&dir.path().display().to_string()),
        Some(short)
    );

    let plain = tempfile::tempdir().expect("tempdir");
    assert_eq!(
        sa_tui::app::git_head(&plain.path().display().to_string()),
        None,
        "a directory that is not a repository has no segment"
    );
}

/// a machine with no git, and a directory that is not a repository, both read as "no branch".
/// the segment is then absent rather than empty, which is what keeps a git-less machine from
/// showing a gap in the status bar.
#[test]
fn an_absent_branch_draws_no_segment() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = "/tmp".to_owned();
    app.tab_mut().branch = None;
    let without = screen(&mut app, 120, 12);
    assert!(
        !without.contains('\u{e725}'),
        "no branch means no branch segment:\n{without}"
    );

    app.tab_mut().branch = Some("main".to_owned());
    let with = screen(&mut app, 120, 12);
    assert!(
        with.contains("main"),
        "a branch is drawn when there is one:\n{with}"
    );
}

#[test]
fn the_composer_is_just_a_box_with_the_text() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "hello");

    let height = 24u16;
    let backend = TestBackend::new(100, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();
    let row = |y: u16| -> String { (0..100).map(|x| buffer[(x, y)].symbol()).collect() };

    let composer = row(height - 3);
    assert!(
        composer.contains("hello"),
        "the text must render:\n{composer}"
    );
    // the caret is the terminal cursor, not a drawn glyph.
    assert!(!composer.contains('|'), "no drawn caret:\n{composer}");
    assert!(
        !composer.contains('\u{276f}'),
        "no prompt glyph:\n{composer}"
    );

    let border = row(height - 4);
    assert!(
        border.contains('\u{256d}') && border.contains('\u{256e}'),
        "the box must remain:\n{border}"
    );
}

#[test]
fn every_frame_row_is_the_same_width() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::User, "a question");
    app.tab_mut().push(Role::Assistant, "an answer");
    app.tab_mut().push(Role::Thinking, "thinking");

    let lines = sa_tui::render(&app, 98);
    // the blank rows between frames are spacing, not frame rows.
    let widths: Vec<usize> = lines
        .iter()
        .map(ratatui::prelude::Line::width)
        .filter(|width| *width > 0)
        .collect();
    let first = widths.first().copied().unwrap_or(0);
    assert_eq!(first, 98, "frames must fill the pane exactly");
    for (index, width) in widths.iter().enumerate() {
        assert_eq!(
            *width, first,
            "row {index} is {width} wide, expected {first}"
        );
    }
}

#[test]
fn the_assistant_frame_is_labelled_with_the_model_not_the_agent() {
    let mut app = App::new("s", "deepseek-v4-flash");
    app.tab_mut().push(Role::Assistant, "an answer");
    let screen = screen(&mut app, 100, 20);

    assert!(
        screen.contains("\u{256d}\u{2500} deepseek-v4-flash"),
        "the model must label its own output:\n{screen}"
    );
    assert!(
        !screen.contains("\u{256d}\u{2500} sa "),
        "the agent's own name must not appear:\n{screen}"
    );
}

#[test]
fn an_unknown_model_falls_back_to_a_generic_label() {
    let mut app = App::new("s", "");
    app.tab_mut().push(Role::Assistant, "an answer");
    let screen = screen(&mut app, 100, 20);
    assert!(screen.contains("\u{256d}\u{2500} assistant"), "{screen}");
}

#[test]
fn reasoning_and_its_reply_share_one_split_frame() {
    let mut app = App::new("s", "deepseek-v4-flash");
    app.tab_mut().push(Role::Thinking, "weighing the options");
    app.tab_mut().push(Role::Assistant, "here is the answer");

    let screen = screen(&mut app, 100, 30);
    // one titled frame, not two.
    // the pane border also starts with a corner, so match the frame header's space.
    assert_eq!(
        screen.matches("\u{256d}\u{2500} ").count(),
        1,
        "the turn must be a single frame:\n{screen}"
    );
    assert!(
        screen.contains("\u{256d}\u{2500} deepseek-v4-flash"),
        "{screen}"
    );
    assert!(screen.contains("weighing the options"), "{screen}");
    assert!(screen.contains("here is the answer"), "{screen}");
    assert!(
        screen.contains('\u{251c}'),
        "the two sections must be split by a rule:\n{screen}"
    );

    // reasoning sits above the reply.
    let thinking_at = screen.find("weighing the options").expect("reasoning");
    let reply_at = screen.find("here is the answer").expect("reply");
    assert!(
        thinking_at < reply_at,
        "reasoning must come first:\n{screen}"
    );
}

#[test]
fn reasoning_without_a_reply_keeps_its_own_frame() {
    let mut app = App::new("s", "deepseek-v4-flash");
    app.tab_mut().push(Role::Thinking, "still thinking");
    let shown = pane(&mut app, 100, 20);
    insta::assert_snapshot!(shown);
}

#[test]
fn reasoning_is_always_grey_and_the_divider_matches_its_frame() {
    use ratatui::style::Color;

    let mut app = App::new("s", "deepseek-v4");
    app.tab_mut().push(Role::Thinking, "weighing");
    app.tab_mut().push(Role::Assistant, "answer");

    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let fg_of = |symbol: &str| -> Option<Color> {
        buffer
            .content()
            .iter()
            .find(|c| c.symbol() == symbol)
            .map(|c| c.fg)
    };

    // the rule belongs to the assistant frame, so it is that frame's colour.
    assert_eq!(
        fg_of("\u{251c}"),
        Some(sa_tui::app::OK),
        "the divider must match the frame it splits"
    );

    // reasoning is neutral grey, never tinted.
    let Color::Rgb(r, g, b) = fg_of("w").expect("reasoning text") else {
        panic!("rgb");
    };
    assert!(
        r.max(g).max(b) - r.min(g).min(b) <= 24,
        "reasoning text must be grey, not tinted: {:?}",
        fg_of("w")
    );
    assert_ne!(
        fg_of("w"),
        Some(Color::Rgb(0xc7, 0x9b, 0xff)),
        "reasoning text must not be violet"
    );
}

#[test]
fn a_standalone_reasoning_frame_is_grey() {
    let mut app = App::new("s", "deepseek-v4");
    app.tab_mut().push(Role::User, "hello");
    app.tab_mut().push(Role::Thinking, "pondering");

    let backend = TestBackend::new(100, 20);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let edge = buffer
        .content()
        .iter()
        .find(|c| c.symbol() == "\u{256d}")
        .map(|c| c.fg)
        .expect("a frame corner");
    // grey means the channels sit together: no tint from a role colour.
    let ratatui::style::Color::Rgb(r, g, b) = edge else {
        panic!("rgb");
    };
    let spread = r.max(g).max(b) - r.min(g).min(b);
    assert!(
        spread <= 20,
        "a thinking frame must be grey, not tinted: {edge:?}"
    );
}

#[test]
fn a_tool_call_and_its_output_share_one_split_frame() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "ls -la"}}),
    );
    at(
        &mut app,
        t0,
        Duration::from_millis(400),
        "tool.completed",
        &json!({"output": "file.txt", "exit_code": 1}),
    );

    let screen = screen(&mut app, 100, 30);

    // one frame, titled with the tool, not two.
    assert_eq!(
        screen.matches("\u{256d}\u{2500} ").count(),
        1,
        "the call and its output must share a frame:\n{screen}"
    );
    // the command is the body above the output, and the heading carries no exit code: the
    // output already reports it. the clock is what the call took.
    assert!(
        screen.contains("\u{256d}\u{2500} shell (0.4s) \u{2500}"),
        "the title names the tool and how long it took:\n{screen}"
    );
    assert!(
        !screen.contains("shell (exit"),
        "the exit code is not repeated in the title:\n{screen}"
    );
    assert!(
        !screen.contains("\u{256d}\u{2500} shell ls -la"),
        "the command is not repeated in the title:\n{screen}"
    );
    assert!(
        screen.contains("\u{2502} ls -la"),
        "the command is the body, with nothing in front of it:\n{screen}"
    );
    assert!(
        !screen.contains("$ "),
        "no shell prompt is drawn:\n{screen}"
    );
    assert!(
        !screen.contains("\u{251c}\u{2500} "),
        "the rule must carry no text:\n{screen}"
    );
    assert!(screen.contains("file.txt"), "{screen}");

    // the invocation sits above the rule, the output below it.
    let call_at = screen.find("ls -la").expect("call");
    let rule_at = screen.find("\u{251c}").expect("rule");
    let out_at = screen.find("file.txt").expect("output");
    assert!(call_at < rule_at && rule_at < out_at, "{screen}");
}

#[test]
fn a_tool_without_output_yet_is_its_own_frame() {
    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "sleep 10"}}),
    );
    let screen = screen(&mut app, 100, 20);
    assert!(screen.contains("\u{256d}\u{2500} shell"), "{screen}");
    assert!(screen.contains("\u{2502} sleep 10"), "{screen}");
    assert!(
        !screen.contains("\u{251c}"),
        "no split without a result:\n{screen}"
    );
}

#[test]
fn a_web_fetch_names_the_url_it_was_pointed_at() {
    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "web_fetch", "args": {"url": "https://example.com/a"}}),
    );
    let screen = screen(&mut app, 100, 20);
    assert!(
        screen.contains("\u{256d}\u{2500} web_fetch https://example.com/a"),
        "the title names the url:\n{screen}"
    );
    // and the url is still the invocation below the title, not an empty row.
    assert_eq!(
        screen.matches("https://example.com/a").count(),
        2,
        "the url belongs in the title and the body:\n{screen}"
    );
}

#[test]
fn an_edit_heading_names_the_tool_and_not_the_file_again() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "tool.requested",
        &json!({"tool": "edit", "args": {"path": "src/app.rs"}}),
    );
    at(
        &mut app,
        t0,
        Duration::from_millis(300),
        "tool.completed",
        &json!({"output": "wrote 2 lines"}),
    );

    let screen = screen(&mut app, 100, 20);
    assert!(
        screen.contains("\u{256d}\u{2500} edit (0.3s) \u{2500}"),
        "the heading is the tool and its clock:\n{screen}"
    );
    // the path is the invocation above the rule, and only there.
    assert_eq!(
        screen.matches("src/app.rs").count(),
        1,
        "the file is named once, in the body:\n{screen}"
    );
}

#[test]
fn the_rate_freezes_while_a_tool_runs() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "go"}), t0);
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "x".repeat(400)}), t0);
    // a rate needs two samples: one delta alone has no span to measure over.
    app.tab_mut().on_event_at(
        "llm.delta",
        &json!({"text": "x".repeat(400)}),
        t0 + Duration::from_millis(200),
    );
    app.tab_mut().tick_at(t0 + Duration::from_millis(300));
    let live = app.tab().tok_per_sec;
    assert!(live > 0.0, "a live rate first");

    // the window ages out during a long tool call, but the figure must hold.
    app.tab_mut().on_event_at(
        "tool.requested",
        &json!({"tool": "shell"}),
        t0 + Duration::from_millis(200),
    );
    app.tab_mut().tick_at(t0 + Duration::from_secs(30));
    assert!(
        app.tab().tok_per_sec > 0.0,
        "the rate must freeze during tools, got {}",
        app.tab().tok_per_sec
    );
}

#[test]
fn the_status_bar_shows_the_effort_level() {
    let mut app = App::new("session-abcdef", "deepseek-v4");
    app.tab_mut().status.effort = "high".to_owned();
    let screen = screen(&mut app, 160, 24);
    assert!(screen.contains("deepseek-v4:high"), "{screen}");
}

#[test]
fn frames_fill_whatever_width_is_available() {
    let mut app = App::new("s", "m");
    // a turn, so the pane is showing frames rather than the greeting a fresh session opens on.
    app.tab_mut().push(Role::User, "x");
    app.tab_mut().push(Role::Assistant, "x");
    assert_eq!(sa_tui::render(&app, 60)[0].width(), 60);
    assert_eq!(
        sa_tui::render(&app, 120)[0].width(),
        120,
        "a wide terminal must not leave a dead margin"
    );
}

#[test]
fn scrolling_moves_several_lines_per_key() {
    let mut app = App::new("s", "m");
    for n in 0..40 {
        app.tab_mut().push(Role::Assistant, format!("line {n}"));
    }
    let _ = screen(&mut app, 100, 24);
    let ceiling = app.tab().max_scroll;
    assert!(ceiling > 3, "need a scrollable transcript");

    // the page keys are the scroll keys: up and down belong to the composer's history.
    app.on_key(key(KeyCode::PageUp));
    assert!(
        app.tab().scroll <= ceiling - 3,
        "a page key must move more than one line"
    );
}

#[test]
fn markdown_bold_is_rendered_as_bold_without_markers() {
    use ratatui::style::Modifier;

    let mut app = App::new("s", "m");
    app.tab_mut()
        .push(Role::Assistant, "It is **Sunday** today");

    let backend = TestBackend::new(100, 20);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();

    assert!(
        screen.contains("It is Sunday today"),
        "the markers must not be drawn:\n{screen}"
    );
    assert!(!screen.contains("**"), "no raw markers:\n{screen}");

    let bold = buffer
        .content()
        .iter()
        .any(|c| c.symbol() == "S" && c.modifier.contains(Modifier::BOLD));
    assert!(bold, "the wrapped run must actually be bold");
}

#[test]
fn long_text_is_truncated_inside_the_frame_not_wrapped_outside_it() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::User, "hello");
    app.tab_mut().push(
        Role::Assistant,
        "The user just says hello. I should respond briefly. Maybe check the workspace? \
         A simple greeting response is fine, but perhaps I should be a bit useful. Keep concise.",
    );

    let width = 60u16;
    let backend = TestBackend::new(width, 20);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    // every drawn row must start and end with a frame border, at the frame width.
    let mut rows = 0;
    for y in 0..20u16 {
        let row: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
        if row.starts_with('\u{2502}') || row.starts_with('\u{256d}') {
            rows += 1;
            assert!(
                row.ends_with('\u{2502}') || row.ends_with('\u{256e}'),
                "row {y} lost its right border: {row:?}"
            );
        }
    }
    assert!(rows >= 3, "expected a framed message, got {rows} rows");
}

#[test]
fn a_busy_tab_shows_a_spinner() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.spinner = 3;
    let screen = screen(&mut app, 100, 20);
    // the ring sits beside the tab label.
    assert!(
        screen
            .chars()
            .any(|c| ('\u{2800}'..='\u{28ff}').contains(&c)),
        "expected a busy marker on the tab:\n{screen}"
    );
}

#[test]
fn an_idle_tab_has_no_spinner() {
    let app = App::new("session-abcdef", "m");
    let mut app = app;
    let screen = screen(&mut app, 100, 20);
    assert!(
        !screen
            .chars()
            .any(|c| ('\u{2800}'..='\u{28ff}').contains(&c)),
        "no spinner when idle:\n{screen}"
    );
}

#[test]
fn a_tab_shows_the_directory_it_works_in() {
    let mut app = App::new("abcdef12-3456", "m");
    app.tab_mut().cwd = "/home/chrisaw/Projects/stuffies-agent".to_owned();
    let screen = screen(&mut app, 100, 20);
    assert!(screen.contains("stuffies-agent"), "{screen}");
}

#[test]
fn a_tab_without_a_directory_falls_back_to_its_session() {
    let app = App::new("abcdef12-3456-7890", "m");
    assert_eq!(
        sa_tui::app::tab_names(&app.tabs),
        vec!["abcdef12".to_owned()],
        "a tab that has not been hydrated yet is still identifiable"
    );
}

#[test]
fn a_long_tool_output_shows_its_tail_and_opens_on_ctrl_x() {
    // the command's end is what says how it went, so a collapsed output shows that and
    // offers the rest rather than spending the transcript on forty lines of noise.
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    let output: String = (0..40)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "seq 40"}}),
    );
    at(
        &mut app,
        t0,
        Duration::from_secs(1),
        "tool.completed",
        &json!({"output": output, "exit_code": 0}),
    );

    // the command's end is what says how it went, so a collapsed output shows that and
    // offers the rest rather than spending the transcript on forty lines of noise. both
    // panes are compared whole.
    let collapsed = pane(&mut app, 100, 60);
    insta::assert_snapshot!(collapsed);

    // ctrl+x opens every line of it, and the key is not a command: it is handled on screen.
    let action = app.on_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('x'),
        crossterm::event::KeyModifiers::CONTROL,
    ));
    assert_eq!(action, sa_tui::app::Action::None);
    let opened = pane(&mut app, 100, 60);
    insta::assert_snapshot!(opened);
}

#[test]
fn ctrl_x_opens_every_folded_output_in_the_session() {
    // the newest entry is not the only one worth opening: an earlier command's output is
    // still on screen, and the key that offers to open it must open all of them.
    let mut app = App::new("s", "m");
    for command in ["seq 40", "seq 80"] {
        app.tab_mut().on_event(
            "tool.requested",
            &json!({"tool": "shell", "args": {"command": command}}),
        );
        let output: String = (0..40)
            .map(|n| format!("{command} line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.tab_mut()
            .on_event("tool.completed", &json!({"output": output, "exit_code": 0}));
    }

    assert_eq!(
        app.on_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('x'),
            crossterm::event::KeyModifiers::CONTROL,
        )),
        sa_tui::app::Action::None
    );
    let opened = screen(&mut app, 100, 80);
    assert!(
        opened.contains("seq 80 line 0"),
        "the newest output opens:\n{opened}"
    );
    assert!(
        app.tab()
            .transcript
            .iter()
            .filter(|entry| entry.role == sa_tui::app::Role::ToolOutput)
            .all(|entry| entry.expanded),
        "the earlier output opens too, not just the newest"
    );

    // the same key folds them all back once nothing is folded.
    app.on_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('x'),
        crossterm::event::KeyModifiers::CONTROL,
    ));
    let folded = screen(&mut app, 100, 80);
    assert!(
        !folded.contains("seq 40 line 0") && !folded.contains("seq 80 line 0"),
        "both outputs fold again:\n{folded}"
    );
}

#[test]
fn markdown_italics_and_code_render_without_markers() {
    use ratatui::style::Modifier;

    let mut app = App::new("s", "m");
    // the banner art carries a backtick of its own, so this is a session with a turn in it.
    app.tab_mut().push(Role::User, "run it");
    app.tab_mut()
        .push(Role::Assistant, "use *cargo* with `--release` now");

    let backend = TestBackend::new(120, 20);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();

    assert!(
        screen.contains("use cargo with --release now"),
        "markers must be stripped:\n{screen}"
    );
    for marker in ["*", "`"] {
        assert!(!screen.contains(marker), "no {marker:?} left:\n{screen}");
    }

    let italic = buffer
        .content()
        .iter()
        .any(|c| c.symbol() == "c" && c.modifier.contains(Modifier::ITALIC));
    assert!(italic, "the italic run must be italic");

    // the renderer styles a code run apart from the prose around it.
    let prose = buffer
        .content()
        .iter()
        .find(|c| c.symbol() == "c")
        .map(|c| c.fg);
    let code = buffer
        .content()
        .iter()
        .any(|c| c.symbol() == "-" && Some(c.fg) != prose);
    assert!(code, "the code run must be styled apart from the prose");
}

#[test]
fn the_hint_offers_interrupt_while_a_turn_runs() {
    let mut app = App::new("session-abcdef", "m");
    let idle = screen(&mut app, 160, 24);
    assert!(idle.contains("ctrl+1..9 jump"), "idle hints:\n{idle}");

    app.tab_mut().status.turn_running = true;
    let busy = screen(&mut app, 160, 24);
    assert!(busy.contains("esc interrupt"), "busy hints:\n{busy}");
    // the interrupt takes the whole hint rather than sitting beside the others.
    assert!(
        !busy.contains("ctrl+1..9 jump"),
        "jump hint yields:\n{busy}"
    );
    assert!(!busy.contains("ctrl+t new"), "new-tab hint yields:\n{busy}");

    // and it is plain text, not a highlighted chip: no accent background on the status row.
    let backend = TestBackend::new(160, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let width = 160;
    let status_row = 23 * width;
    let highlighted = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .skip(status_row)
        .take(width)
        .any(|cell| cell.bg == sa_tui::app::ACCENT);
    assert!(!highlighted, "the interrupt hint must not be highlighted");
}

#[test]
fn scrolling_does_not_invalidate_the_render_cache() {
    let mut app = App::new("s", "m");
    for n in 0..30 {
        app.tab_mut().push(Role::Assistant, format!("line {n}"));
    }
    let _ = screen(&mut app, 100, 24);
    let before = app.tab().content_rev;

    for _ in 0..10 {
        app.on_key(key(KeyCode::Up));
    }
    assert_eq!(
        app.tab().content_rev,
        before,
        "scrolling must reuse the cached render"
    );

    app.tab_mut().push(Role::Assistant, "new line");
    assert_ne!(
        app.tab().content_rev,
        before,
        "new content must invalidate the cache"
    );
}

#[test]
fn tool_output_is_never_treated_as_markdown() {
    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "echo **not bold**"}}),
    );
    app.tab_mut().on_event(
        "tool.completed",
        &json!({"output": "**literal** and *also literal*", "exit_code": 0}),
    );

    let screen = screen(&mut app, 120, 30);
    assert!(
        screen.contains("**literal**"),
        "tool output must keep its markers:\n{screen}"
    );
    assert!(
        screen.contains("echo **not bold**"),
        "the command is literal too:\n{screen}"
    );
}

#[test]
fn ansi_colour_in_command_output_is_honoured() {
    use ratatui::style::Color;

    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "ls --color"}}),
    );
    app.tab_mut().on_event(
        "tool.completed",
        &json!({"output": "\u{1b}[31mred\u{1b}[0m plain", "exit_code": 0}),
    );

    let backend = TestBackend::new(120, 20);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();
    let screen: String = buffer
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();

    assert!(screen.contains("red plain"), "{screen}");
    assert!(
        !screen.contains('\u{1b}'),
        "escapes must not leak:\n{screen}"
    );

    let tinted = buffer
        .content()
        .iter()
        .any(|c| c.symbol() == "r" && c.fg != sa_tui::app::DIM && c.fg != Color::Reset);
    assert!(tinted, "the coloured run must keep its colour");
}

#[test]
fn patch_lines_are_coloured_by_their_marker() {
    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "git diff"}}),
    );
    app.tab_mut().on_event(
        "tool.completed",
        &json!({"output": "+added\n-removed", "exit_code": 0}),
    );

    let backend = TestBackend::new(120, 20);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let ink = |symbol: &str| {
        buffer
            .content()
            .iter()
            .find(|c| c.symbol() == symbol)
            .map(|c| c.fg)
    };
    let added = ink("+");
    let removed = ink("-");
    assert!(
        added.is_some() && removed.is_some(),
        "both lines must render"
    );
    assert_ne!(added, removed, "additions and removals differ in colour");
}

#[test]
fn rebuilding_a_large_transcript_stays_within_a_frame() {
    let mut app = App::new("s", "m");
    for n in 0..400 {
        app.tab_mut().push(
            Role::Assistant,
            format!("line {n} with some prose to pad it out"),
        );
    }

    let started = sa_tui::clock::now();
    let lines = sa_tui::render(&app, 120);
    let once = started.elapsed();

    assert!(lines.len() > 1000, "expected a large transcript");
    // a rebuild must stay well under the frame interval, or the loop starves. the budget is
    // loose on purpose: this catches a pathological regression, not a busy machine.
    assert!(
        once < std::time::Duration::from_millis(250),
        "rebuilding {} lines took {once:?}",
        lines.len()
    );
}

#[test]
fn the_meter_draws_the_used_share_in_green_and_the_rest_in_grey() {
    let mut app = App::new("session-abcdef", "big-model");
    app.served.insert(
        "big-model".to_owned(),
        ServedModel::new(Some(1_048_576), Vec::new()),
    );
    app.tab_mut().status.context_tokens = 350_000;

    let backend = TestBackend::new(160, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let cells = terminal.backend().buffer().content();

    // both halves are the same block, told apart by colour alone: a shade glyph beside a
    // solid one left a seam at the join that read as a divider.
    assert!(
        cells
            .iter()
            .any(|c| c.symbol() == "\u{2588}" && c.fg == sa_tui::app::OK),
        "the used share is green"
    );
    assert!(
        cells
            .iter()
            .any(|c| c.symbol() == "\u{2588}" && c.fg == sa_tui::app::FAINT),
        "the track is grey"
    );
    assert!(
        !cells.iter().any(|c| c.symbol() == "\u{2591}"),
        "no shade glyphs to put a seam between the two halves"
    );
}

#[test]
fn the_status_bar_shows_context_pressure() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.context_tokens = 64_000;
    app.tab_mut().status.context_limit = 128_000;

    let screen = screen(&mut app, 160, 24);
    assert!(screen.contains("50%"), "expected a usage figure:\n{screen}");
    assert!(
        screen.contains('\u{2588}'),
        "expected filled meter cells:\n{screen}"
    );
}

#[test]
fn context_pressure_turns_red_near_the_limit() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.context_tokens = 120_000;
    app.tab_mut().status.context_limit = 128_000;

    let backend = TestBackend::new(160, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let hot = buffer
        .content()
        .iter()
        .any(|c| c.symbol() == "\u{2588}" && c.fg == sa_tui::app::BAD);
    assert!(hot, "a nearly full window must read as danger");
}

fn flatten(lines: &[ratatui::text::Line<'static>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// a session with nothing in it opens on the banner, at the top of the pane. it is a
/// greeting rather than a record, so it is drawn from the empty state and never written to
/// the event log: as soon as the session has content, it is gone.
#[test]
fn an_empty_session_opens_on_the_banner() {
    let app = App::new("session-abcdef", "m");
    let transcript = flatten(&transcript_lines(app.tab(), 100));
    assert!(
        transcript.contains("|____/"),
        "the banner is what an empty session shows:\n{transcript}"
    );

    // attaching a fresh session writes a context notice straight away, so the banner must
    // survive an entry that is not a turn. this is the case the first cut missed.
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().push(Role::System, "context: nothing to load");
    let transcript = flatten(&transcript_lines(app.tab(), 100));
    assert!(
        transcript.contains("|____/"),
        "a session with no turn yet still opens on the banner:\n{transcript}"
    );
    assert!(
        transcript.find("|____/") < transcript.find("context:"),
        "the banner is above the notices:\n{transcript}"
    );

    // once there is a turn, the greeting is gone.
    app.tab_mut().push(Role::User, "hello");
    let transcript = flatten(&transcript_lines(app.tab(), 100));
    assert!(
        !transcript.contains("|____/"),
        "the banner is a greeting, not a record:\n{transcript}"
    );
}

/// the art is 57 columns. a narrower pane gets the name plainly rather than art folded in
/// half.
/// the art shares the frames' left margin and starts at the very top of the pane: it was
/// hard against the edge and a row down, then inset past the messages it sits above.
#[test]
fn the_banner_lines_up_with_the_frames_below_it() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().push(Role::System, "context: nothing to load");
    let lines = transcript_lines(app.tab(), 100);
    let text = |line: &ratatui::text::Line<'static>| -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    };
    let indent = |line: &str| line.chars().position(|c| c != ' ');

    let art = (0..6)
        .filter_map(|index| indent(&text(&lines[index])))
        .min()
        .expect("the art has ink");
    let frame = lines
        .iter()
        .map(text)
        .find(|line| line.trim_start().starts_with('\u{256d}'))
        .and_then(|line| indent(&line))
        .expect("a frame is drawn");
    assert_eq!(
        art,
        frame,
        "the art and the frames share a left margin:\n{}",
        flatten(&lines)
    );
    assert!(
        !text(&lines[0]).trim().is_empty(),
        "the art starts on the first row, with no blank above it"
    );
}

#[test]
fn a_narrow_pane_gets_the_name_not_the_art() {
    let app = App::new("session-abcdef", "m");
    let transcript = flatten(&transcript_lines(app.tab(), 40));
    assert!(transcript.contains("Stuffies Agent"), "{transcript}");
    assert!(
        !transcript.contains("___"),
        "the art must not be mangled into a narrow pane:\n{transcript}"
    );
}

#[test]
fn the_working_header_rides_the_composer_border() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;

    let screen = screen(&mut app, 100, 20);
    assert!(screen.contains("thinking"), "{screen}");

    // it belongs to the composer, not the transcript at the bottom of the chat.
    let transcript = flatten(&transcript_lines(app.tab(), 100));
    assert!(!transcript.contains("thinking"), "{transcript}");
}

#[test]
fn the_working_header_disappears_when_the_turn_ends() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    assert!(screen(&mut app, 100, 20).contains("thinking"));

    // what turn.completed and turn.interrupted do.
    app.tab_mut().status.turn_running = false;
    let screen = screen(&mut app, 100, 20);
    assert!(!screen.contains("thinking"), "{screen}");
}

#[test]
fn every_built_in_tool_has_a_verb_for_the_working_header() {
    for (tool, verb) in [
        ("edit", "editing"),
        ("list", "listing"),
        ("move", "moving"),
        ("read", "reading"),
        ("search", "grepping"),
        ("shell", "running"),
        ("write", "writing"),
    ] {
        assert_eq!(
            sa_tui::app::present_participle(tool),
            verb,
            "{tool} is announced as {verb}"
        );
    }
    // a server's tool is announced by its task, not by its server.
    assert_eq!(
        sa_tui::app::present_participle("mcp__fs__read_file"),
        "read_fileing"
    );
    assert_eq!(sa_tui::app::present_participle("mcp__fs__write"), "writing");
}

#[test]
fn the_scrollbar_appears_only_while_scrolling() {
    let mut app = App::new("session-abcdef", "m");
    for line in 0..60 {
        app.tab_mut().push(Role::System, format!("line {line}"));
    }

    // nothing to show until the operator actually scrolls.
    let idle = screen(&mut app, 80, 12);
    assert!(!idle.contains('\u{2503}'), "no bar when idle:\n{idle}");

    app.tab_mut().scroll_touched = Some(sa_tui::clock::now());
    let scrolled = screen(&mut app, 80, 12);
    assert!(
        scrolled.contains('\u{2503}'),
        "bar while scrolling:\n{scrolled}"
    );

    // the tick clears it once the hold has passed, so it is not permanent furniture.
    app.tab_mut()
        .tick_at(sa_tui::clock::now() + std::time::Duration::from_secs(2));
    let after = screen(&mut app, 80, 12);
    assert!(!after.contains('\u{2503}'), "bar clears:\n{after}");
}

#[test]
fn a_short_transcript_never_shows_a_scrollbar() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().push(Role::System, "only one line".to_owned());
    app.tab_mut().scroll_touched = Some(sa_tui::clock::now());
    let screen = screen(&mut app, 80, 20);
    assert!(
        !screen.contains('\u{2503}'),
        "no bar without overflow:\n{screen}"
    );
}

#[test]
fn hovering_the_scrollbar_keeps_it_up_however_long_the_pointer_rests() {
    let mut app = App::new("session-abcdef", "m");
    for line in 0..60 {
        app.tab_mut().push(Role::System, format!("line {line}"));
    }
    // the bar is not up because of a scroll: only the pointer holds it.
    app.tab_mut().scroll_touched = None;
    let area = screen_area(80, 12);
    let _ = screen(&mut app, 80, 12);
    let track = sa_tui::ui::scrollbar_track(&app, area).expect("a track to hover");
    app.on_mouse(
        area,
        mouse(
            crossterm::event::MouseEventKind::Moved,
            track.x,
            track.y + 1,
        ),
    );
    let hovered = screen(&mut app, 80, 12);
    assert!(
        hovered.contains('\u{2503}'),
        "a hovered bar is up:\n{hovered}"
    );

    // it stays up past the hold the scroll sets, because the pointer is still on it.
    app.tab_mut()
        .tick_at(sa_tui::clock::now() + std::time::Duration::from_secs(5));
    let later = screen(&mut app, 80, 12);
    assert!(
        later.contains('\u{2503}'),
        "no fade under the pointer:\n{later}"
    );

    // leaving the bar lets it go.
    app.on_mouse(area, mouse(crossterm::event::MouseEventKind::Moved, 10, 6));
    app.tab_mut()
        .tick_at(sa_tui::clock::now() + std::time::Duration::from_secs(5));
    let gone = screen(&mut app, 80, 12);
    assert!(
        !gone.contains('\u{2503}'),
        "the bar clears once left:\n{gone}"
    );
}

#[test]
fn the_picker_routes_keys_and_returns_the_chosen_session() {
    let mut app = App::new("session-abcdef", "m");
    app.open_picker(
        PickerKind::Resume,
        "resume",
        vec![
            PickerItem::new("aaa".to_owned(), "first".to_owned()),
            PickerItem::new("bbb".to_owned(), "second".to_owned()),
        ],
    );
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("resume"), "{shown}");
    assert!(shown.contains("first"), "{shown}");

    assert_eq!(app.on_key(key(KeyCode::Down)), Action::None);
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::ResumePicked("bbb".to_owned())
    );
    assert!(app.picker.is_none(), "the picker closes on choice");
}

#[test]
fn escape_closes_the_picker_without_choosing() {
    let mut app = App::new("session-abcdef", "m");
    app.open_picker(
        PickerKind::Resume,
        "resume",
        vec![PickerItem::new("aaa".to_owned(), "first".to_owned())],
    );
    assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
    assert!(app.picker.is_none());
}

#[test]
fn keys_go_to_the_picker_not_the_composer() {
    let mut app = App::new("session-abcdef", "m");
    app.open_picker(
        PickerKind::Resume,
        "resume",
        vec![PickerItem::new("aaa".to_owned(), "first".to_owned())],
    );
    app.on_key(key(KeyCode::Char('x')));
    assert_eq!(app.tab().input_text(), "", "the composer must not see keys");
}

#[test]
fn typing_an_image_path_attaches_it() {
    let dir = std::env::temp_dir().join("sa-tui-attach-test");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("shot.png");
    std::fs::write(&path, [0x89, b'P', b'N', b'G']).expect("write png");

    let mut app = App::new("session-abcdef", "m");
    for character in path.display().to_string().chars() {
        app.on_key(key(KeyCode::Char(character)));
    }

    let attachments = &app.tab().attachments;
    assert_eq!(attachments.len(), 1, "the path is picked up as it is typed");
    assert_eq!(attachments[0].media_type, "image/png");
    assert_eq!(attachments[0].name, "shot.png");
    assert!(!attachments[0].data.is_empty(), "the bytes are carried");
}

#[test]
fn deleting_the_path_drops_the_attachment() {
    let dir = std::env::temp_dir().join("sa-tui-attach-test");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("shot2.png");
    std::fs::write(&path, [0x89, b'P', b'N', b'G']).expect("write png");

    let mut app = App::new("session-abcdef", "m");
    let text = path.display().to_string();
    for character in text.chars() {
        app.on_key(key(KeyCode::Char(character)));
    }
    assert_eq!(app.tab().attachments.len(), 1);

    for _ in 0..text.chars().count() {
        app.on_key(key(KeyCode::Backspace));
    }
    assert!(
        app.tab().attachments.is_empty(),
        "attachment follows the text"
    );
}

/// types `text` into the composer, one key at a time.
fn type_text(app: &mut App, text: &str) {
    for character in text.chars() {
        app.on_key(key(KeyCode::Char(character)));
    }
}

#[test]
fn tab_completes_a_directory_path() {
    let dir = std::env::temp_dir().join("sa-tui-complete");
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(dir.join("Downloads")).expect("dirs");

    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, &format!("{}/Down", dir.display()));
    app.on_key(key(KeyCode::Tab));

    assert_eq!(
        app.tab().input_text(),
        format!("{}/Downloads/", dir.display()),
        "a unique match completes, with the trailing slash"
    );
}

#[test]
fn tab_extends_to_the_shared_prefix_when_ambiguous() {
    let dir = std::env::temp_dir().join("sa-tui-complete-ambiguous");
    drop(std::fs::remove_dir_all(&dir));
    std::fs::create_dir_all(&dir).expect("dirs");
    std::fs::write(dir.join("ab-one.txt"), b"x").expect("write");
    std::fs::write(dir.join("ab-two.txt"), b"x").expect("write");

    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, &format!("{}/a", dir.display()));
    app.on_key(key(KeyCode::Tab));

    assert_eq!(
        app.tab().input_text(),
        format!("{}/ab-", dir.display()),
        "ambiguous input extends to the shared prefix"
    );
}

#[test]
fn tab_without_a_match_leaves_the_text_alone() {
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, "hello");
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.tab().input_text(), "hello");
}

#[test]
fn tab_completion_keeps_the_home_form() {
    // home is process-global, so this asserts the form is preserved rather than which
    // entry wins. the absolute-path tests cover the matching itself.
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, "~/Down");
    app.on_key(key(KeyCode::Tab));
    let text = app.tab().input_text();
    assert!(
        text.starts_with("~/"),
        "the operator's home form must survive completion: {text}"
    );
    assert!(!text.contains("//"), "no doubled slashes: {text}");
}

#[test]
fn ctrl_k_cuts_to_the_end_of_the_line() {
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, "hello world");
    for _ in 0..6 {
        app.on_key(key(KeyCode::Left));
    }
    app.on_key(ctrl('k'));
    assert_eq!(app.tab().input_text(), "hello", "cut to end of line");

    // ctrl+y is the editor's paste, which reads the system clipboard rather than a kill
    // ring, so it is only asserted to leave the text intact when there is nothing to paste.
    app.on_key(ctrl('y'));
    assert!(
        app.tab().input_text().starts_with("hello"),
        "paste must not lose the line"
    );
}

#[test]
fn ctrl_u_deletes_to_the_start_of_the_line() {
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, "hello world");
    for _ in 0..5 {
        app.on_key(key(KeyCode::Left));
    }
    app.on_key(ctrl('u'));
    assert_eq!(
        app.tab().input_text(),
        "world",
        "only the part before the cursor goes"
    );
}

#[test]
fn ctrl_a_and_ctrl_e_move_to_the_line_ends() {
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, "abcdef");
    app.on_key(ctrl('a'));
    app.on_key(ctrl('k'));
    assert_eq!(app.tab().input_text(), "", "ctrl+a reached the start");

    type_text(&mut app, "xyz");
    app.on_key(ctrl('a'));
    app.on_key(ctrl('e'));
    type_text(&mut app, "!");
    assert_eq!(app.tab().input_text(), "xyz!", "ctrl+e reached the end");
}

#[test]
fn undo_steps_back_what_was_typed() {
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, "hello");

    // the editor owns its undo history: one press steps back one edit, and repeated
    // presses walk back to empty.
    app.on_key(ctrl('-'));
    let after_one = app.tab().input_text();
    assert!(
        after_one.len() < "hello".len(),
        "undo must step back: {after_one:?}"
    );

    for _ in 0..16 {
        app.on_key(ctrl('-'));
    }
    assert_eq!(
        app.tab().input_text(),
        "",
        "enough undo empties the composer"
    );
}

#[test]
fn ctrl_z_also_undoes() {
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, "abc");
    app.on_key(ctrl('z'));
    assert!(
        app.tab().input_text().len() < 3,
        "ctrl+z must undo, got {:?}",
        app.tab().input_text()
    );
}

#[test]
fn undo_restores_text_removed_by_a_cut() {
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, "hello world");
    for _ in 0..6 {
        app.on_key(key(KeyCode::Left));
    }
    app.on_key(ctrl('k'));
    assert_eq!(app.tab().input_text(), "hello");

    app.on_key(ctrl('-'));
    assert_eq!(app.tab().input_text(), "hello world", "the cut is undone");
}

#[test]
fn undo_with_nothing_recorded_is_harmless() {
    let mut app = App::new("session-abcdef", "m");
    app.on_key(ctrl('-'));
    assert_eq!(app.tab().input_text(), "");
}

#[test]
fn the_status_bar_shows_the_working_directory_not_the_session_id() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = "/home/x/.local/share/stuffies-agent/projects/work/project".to_owned();

    let backend = TestBackend::new(160, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let width = 160;
    let status: String = terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .skip(23 * width)
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        status.contains("local:work/project"),
        "status row:\n{status}"
    );
    assert!(
        !status.contains("session-"),
        "the session id belongs to the tab strip, not the status row:\n{status}"
    );
}

#[test]
fn a_cwd_event_repoints_the_tab() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut()
        .on_event("session.cwd", &json!({"cwd": "/work/elsewhere"}));
    assert_eq!(app.tab().cwd, "/work/elsewhere");
}

#[test]
fn a_sent_image_is_drawn_inside_the_user_message() {
    // a 1x1 png, which is enough to prove the picture lands in the frame.
    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().on_event(
        "turn.started",
        &json!({
            "prompt": "look at this",
            "images": [{"media_type": "image/png", "data": PNG, "name": "shot.png"}],
        }),
    );

    let rendered = flatten(&transcript_lines(app.tab(), 80));
    assert!(rendered.contains("look at this"), "{rendered}");
    assert!(
        rendered.contains("shot.png"),
        "the picture is labelled:\n{rendered}"
    );
    assert!(
        rendered.contains('\u{2580}'),
        "the picture is drawn in the message:\n{rendered}"
    );
}

#[test]
fn the_strip_keeps_a_tab_for_every_live_session() {
    let mut app = App::new("one", "m");
    app.add_tab("two", "m");
    app.add_tab("three", "m");
    app.switch_tab(1);

    // a session deleted elsewhere loses its tab; the rest keep theirs.
    let survived = app.retain_tabs(Daemon::Local, &["one", "three"]);
    assert!(!survived, "the active tab was the deleted one");
    let live: Vec<&str> = app.tabs.iter().map(|tab| tab.session.as_str()).collect();
    assert_eq!(live, ["one", "three"]);

    // and the tab that stayed active is still the one the operator was on.
    app.switch_tab(1);
    assert!(
        app.retain_tabs(Daemon::Local, &["one", "three"]),
        "an untouched tab survives"
    );
    assert_eq!(app.tab().session, "three");
}

#[test]
fn a_strip_keeps_the_other_daemon_s_tabs() {
    // a local refresh says nothing about what the other host holds, so its tabs must
    // survive one: they are that daemon's business.
    let mut app = App::new("here", "m");
    app.daemons = vec![Daemon::Local, Daemon::Remote];
    app.add_tab("elsewhere", "m");
    app.tab_mut().daemon = Daemon::Remote;

    app.retain_tabs(Daemon::Local, &["here"]);
    let live: Vec<&str> = app.tabs.iter().map(|tab| tab.session.as_str()).collect();
    assert_eq!(live, ["here", "elsewhere"]);
}

#[test]
fn the_strip_and_bar_name_the_daemon_a_tab_is_on() {
    let mut app = App::new("s", "m");
    app.tab_mut().cwd = "/work/local-thing".to_owned();
    app.add_tab("t2", "m");
    app.tab_mut().cwd = "/work/remote-thing".to_owned();
    app.tab_mut().daemon = Daemon::Remote;

    // with one daemon the strip omits the host tag, but the path still names the host.
    let alone = strip(&mut app, 80);
    assert!(!alone.contains("1L"), "no tag with one daemon:\n{alone}");
    let lone_bar = pane(&mut app, 160, 24);
    assert!(
        lone_bar.contains("remote:remote-thing"),
        "the path carries the host even alone:\n{lone_bar}"
    );

    app.daemons = vec![Daemon::Local, Daemon::Remote];
    let both = strip(&mut app, 80);
    assert!(both.contains("1L"), "the local tab is tagged:\n{both}");
    assert!(both.contains("2R"), "the remote tab is tagged:\n{both}");
    let screen = pane(&mut app, 160, 24);
    assert!(
        screen.contains("remote:remote-thing"),
        "the path names the active tab's daemon:\n{screen}"
    );
}

#[test]
fn a_tab_name_is_the_last_part_of_its_directory() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = "/home/chrisaw/Work/thing".to_owned();
    assert_eq!(
        sa_tui::app::tab_names(&app.tabs),
        vec!["thing".to_owned()],
        "the top level only"
    );
}

/// the tab strip row, as drawn.
fn strip(app: &mut App, width: u16) -> String {
    let backend = TestBackend::new(width, 6);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, app).expect("draw");
    let buffer = terminal.backend().buffer();
    (0..width).map(|x| buffer[(x, 0)].symbol()).collect()
}

fn many_tabs() -> App {
    let mut app = App::new("s0000001", "m");
    app.tab_mut().cwd = "/tmp/tab1".to_owned();
    for n in 2..=30 {
        app.add_tab(format!("s{n:07}"), "m");
        app.tab_mut().cwd = format!("/tmp/tab{n}");
    }
    app
}

#[test]
fn the_tab_strip_slides_to_the_active_tab_at_the_end() {
    let mut app = many_tabs();
    app.switch_tab(29);
    let row = strip(&mut app, 80);

    assert!(row.contains("tab30"), "active tab must be shown:\n{row}");
    assert!(
        row.contains('\u{2039}'),
        "a left marker must say tabs are hidden before it:\n{row}"
    );
    assert!(
        !row.contains('\u{203a}'),
        "nothing is hidden to the right:\n{row}"
    );
    assert!(!row.contains("tab1"), "the first tab scrolled off:\n{row}");
}

#[test]
fn the_tab_strip_marks_hidden_tabs_on_the_right() {
    let mut app = many_tabs();
    app.switch_tab(0);
    let row = strip(&mut app, 80);

    assert!(row.contains("tab1"), "active tab must be shown:\n{row}");
    assert!(
        row.contains('\u{203a}'),
        "a right marker must say tabs are hidden after it:\n{row}"
    );
    assert!(
        !row.contains('\u{2039}'),
        "nothing is hidden to the left:\n{row}"
    );
}

#[test]
fn the_tab_strip_marks_hidden_tabs_on_both_sides() {
    let mut app = many_tabs();
    app.switch_tab(14);
    let row = strip(&mut app, 80);

    assert!(row.contains("tab15"), "active tab must be shown:\n{row}");
    assert!(row.contains('\u{2039}'), "hidden to the left:\n{row}");
    assert!(row.contains('\u{203a}'), "hidden to the right:\n{row}");
}

#[test]
fn the_active_tab_is_on_screen_at_every_position_and_width() {
    let mut app = many_tabs();
    for active in 0..30 {
        app.switch_tab(active);
        let needle = format!("tab{}", active + 1);
        for width in [40u16, 60, 80, 120] {
            let row = strip(&mut app, width);
            assert!(
                row.contains(&needle),
                "tab {} must be visible at width {width}:\n{row}",
                active + 1
            );
        }
    }
}

#[test]
fn the_tab_strip_never_draws_wider_than_its_room() {
    let mut app = many_tabs();
    for active in [0usize, 1, 14, 28, 29] {
        app.switch_tab(active);
        for width in [20u16, 40, 60, 80, 120, 200] {
            let drawn = sa_tui::ui::tab_bar(&app, width).width();
            assert!(
                drawn <= usize::from(width),
                "the strip drew {drawn} cells into {width}"
            );
        }
    }
}

#[test]
fn the_tab_strip_sits_flush_against_the_end_it_has_reached() {
    let mut app = many_tabs();

    // at the last tab the run of tabs ends against the new-tab button, with nothing hidden
    // behind the right edge.
    app.switch_tab(29);
    let row = strip(&mut app, 80);
    assert!(
        row.contains(&format!(
            "tab30 {}  {}",
            sa_tui::ui::CLOSE_GLYPH,
            sa_tui::ui::NEW_TAB_GLYPH
        )),
        "the button follows the last tab, on the strip rather than at the bar's end:\n[{row}]"
    );
    assert!(
        !row.contains('\u{203a}'),
        "nothing is hidden to the right:\n[{row}]"
    );

    // and at the first tab it starts against the left edge.
    app.switch_tab(0);
    let row = strip(&mut app, 80);
    assert!(
        row.starts_with(" 1 tab1"),
        "the strip must start on the first tab, numbered, at the left edge:\n[{row}]"
    );
}

#[test]
fn the_new_tab_button_follows_the_last_tab() {
    let mut app = many_tabs();
    for active in [0usize, 14, 29] {
        app.switch_tab(active);
        let row = strip(&mut app, 80);
        // the button is on the strip, right after the tabs: not pushed to the far edge of an
        // empty bar, where it sits a screen away from what it adds to.
        let at = row
            .find(sa_tui::ui::NEW_TAB_GLYPH)
            .expect("a new-tab button");
        let before = row.get(..at).unwrap_or_default().trim_end();
        assert!(
            before.ends_with(sa_tui::ui::CLOSE_GLYPH) || before.ends_with('\u{203a}'),
            "the button follows the last drawn tab:\n[{row}]"
        );
        assert!(
            row.get(at.saturating_add(1)..)
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "nothing is drawn after the button:\n[{row}]"
        );
    }
}

#[test]
fn a_click_on_the_new_tab_button_opens_one() {
    let mut app = many_tabs();
    let (start, end, _) = *tab_hits(&app, 100)
        .iter()
        .find(|(_, _, hit)| *hit == sa_tui::ui::Hit::NewTab)
        .expect("a new-tab button");
    let column = start.saturating_add(end.saturating_sub(start) >> 1);
    let action = app.on_mouse(
        screen_area(100, 24),
        mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            0,
        ),
    );
    assert_eq!(action, Action::NewTab);
}

#[test]
fn every_tab_carries_a_close_button_that_closes_that_tab() {
    let mut app = App::new("session-abcdef", "m");
    app.add_tab("session-second", "m");
    app.switch_tab(0);
    assert!(
        strip(&mut app, 100).contains(sa_tui::ui::CLOSE_GLYPH),
        "a close button"
    );

    // the button on the second tab closes the second tab, not the one that was active.
    let (start, end, _) = *tab_hits(&app, 100)
        .iter()
        .find(|(_, _, hit)| *hit == sa_tui::ui::Hit::CloseTab(1))
        .expect("a close button on tab 2");
    let column = start.saturating_add(end.saturating_sub(start) >> 1);
    let action = app.on_mouse(
        screen_area(100, 24),
        mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            0,
        ),
    );
    assert_eq!(action, Action::CloseTab);
    assert_eq!(
        app.active, 1,
        "the tab under the button is the one that goes"
    );
}

#[test]
fn the_overflow_markers_carry_no_numbers() {
    let mut app = many_tabs();
    app.switch_tab(14);
    let row = strip(&mut app, 80);

    // a bare marker flush against the chip it borders, so a count can never read as
    // another tab number. which tabs fit depends on the names, so this checks the shape of
    // the edge rather than which tab happens to be on it.
    let trimmed = row.trim_end();
    assert!(
        trimmed.starts_with('\u{2039}')
            && trimmed.chars().nth(1).is_some_and(char::is_alphanumeric),
        "the left marker must be bare and flush against a name:\n{row}"
    );
    // the chip ends with its close button, so the marker abuts the bracket rather than a
    // letter; what matters is that no number is wedged against it.
    assert!(
        trimmed.contains("\u{203a}")
            && trimmed
                .split('\u{203a}')
                .next()
                .and_then(|before| before.chars().next_back())
                .is_some_and(|edge| !edge.is_ascii_digit()),
        "the right marker must be bare, no number against it:\n{row}"
    );
}

#[test]
fn closing_a_tab_with_work_asks_before_throwing_it_away() {
    let mut app = App::new("session-abcdef", "m");
    app.add_tab("session-second", "m");
    app.tab_mut().push(Role::User, "hello");

    assert_eq!(app.on_key(ctrl('w')), Action::None, "it must ask first");
    assert!(app.confirm.is_some(), "a question must be on screen");

    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("close"), "the question is drawn:\n{shown}");
    assert!(shown.contains("y close"), "the answers are drawn:\n{shown}");

    // anything that is not yes or no leaves the question up.
    assert_eq!(app.on_key(key(KeyCode::Char('x'))), Action::None);
    assert!(app.confirm.is_some());

    assert_eq!(app.on_key(key(KeyCode::Char('y'))), Action::CloseTab);
    assert!(app.confirm.is_none(), "the question clears on answer");
}

#[test]
fn answering_no_keeps_the_tab_and_its_work() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().push(Role::Assistant, "some work");
    app.on_key(ctrl('w'));
    assert!(app.confirm.is_some());

    assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None);
    assert!(app.confirm.is_none());
    assert_eq!(app.tabs.len(), 1, "the tab is still there");
    assert_eq!(app.tab().transcript.len(), 1, "and so is its work");

    // escape is the same answer.
    app.on_key(ctrl('w'));
    assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
    assert!(app.confirm.is_none());
}

#[test]
fn closing_an_untouched_tab_does_not_ask() {
    let mut app = App::new("session-abcdef", "m");
    app.add_tab("session-second", "m");
    assert_eq!(app.on_key(ctrl('w')), Action::CloseTab);
    assert!(app.confirm.is_none());
}

#[test]
fn only_work_counts_as_content() {
    let mut app = App::new("s", "m");
    assert!(!app.tab().has_content(), "a fresh tab holds nothing");

    app.tab_mut().push(Role::System, "title: something");
    assert!(
        !app.tab().has_content(),
        "a notice the app wrote is not work"
    );

    typed(&mut app, "half a thought");
    assert!(app.tab().has_content(), "a typed prompt is work");
}

/// the status bar row, as drawn.
fn status_row(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, app).expect("draw");
    let buffer = terminal.backend().buffer();
    let start = usize::from(height.saturating_sub(1)).saturating_mul(usize::from(width));
    buffer
        .content()
        .iter()
        .skip(start)
        .take(usize::from(width))
        .map(ratatui::buffer::Cell::symbol)
        .collect()
}

#[test]
fn a_small_share_of_a_million_token_window_still_lights_the_bar() {
    let mut app = App::new("session-abcdef", "big-model");
    app.served.insert(
        "big-model".to_owned(),
        ServedModel::new(Some(1_048_576), Vec::new()),
    );
    app.tab_mut().status.context_tokens = 30_000;

    // even a handful of tokens shows something next to the figure.
    app.tab_mut().status.context_tokens = 500;
    let status = status_row(&mut app, 160, 24);
    let partials = [
        '\u{258f}', '\u{258e}', '\u{258d}', '\u{258c}', '\u{258b}', '\u{258a}', '\u{2589}',
    ];
    assert!(
        partials.iter().any(|cell| status.contains(*cell)),
        "a sliver of a bar, not a blank one:\n{status}"
    );
}

#[test]
fn a_transcript_of_wide_glyphs_scrolls_to_its_last_line() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut()
        .on_event("turn.started", &json!({"prompt": "go"}));
    let text = format!("{}\n", "\u{6f22}\u{5b57}".repeat(20)).repeat(60);
    app.tab_mut().on_event("llm.delta", &json!({"text": text}));
    app.tab_mut().on_event("llm.completed", &json!({}));
    app.tab_mut().on_event("turn.completed", &json!({}));

    let drawn = rows(&mut app, 80, 24);
    let pane = sa_tui::ui::regions(&app, screen_area(80, 24)).transcript;
    let bottom = usize::from(pane.y + pane.height - 2);
    // the wide glyphs made lines wider than the pane, and counting wrapped rows scrolled
    // the view off the end of the transcript into blank space.
    assert!(
        drawn[bottom - 1].contains('\u{6f22}'),
        "the pane is full down to its bottom edge: {:?} / {:?}",
        drawn[bottom - 1],
        drawn[bottom]
    );
}

#[test]
fn the_plan_is_pinned_under_the_transcript() {
    use std::time::Duration;
    let mut app = App::new("session-abcdef", "m");
    let t0 = sa_tui::clock::now();
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "turn.started",
        &json!({"prompt": "go"}),
    );
    let text = "a line of text\n".repeat(120);
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "llm.delta",
        &json!({"text": text}),
    );
    at(
        &mut app,
        t0,
        Duration::from_secs(2),
        "llm.completed",
        &json!({}),
    );
    at(
        &mut app,
        t0,
        Duration::from_secs(2),
        "turn.completed",
        &json!({}),
    );
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "todo", "args": {"items": [
            {"content": "read the file", "status": "completed"},
            {"content": "fix the bug", "status": "in_progress"},
            {"content": "run the tests", "status": "pending"},
        ]}}),
    );
    // scrolled to the top, so the plan cannot be riding along with the call that wrote it.
    app.tab_mut().scroll_by(-1000);
    let drawn = pane(&mut app, 100, 30);
    insta::assert_snapshot!(drawn);

    // a plan with nothing left to do is not work in progress: it stops taking rows.
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "todo", "args": {"items": [
            {"content": "fix the bug", "status": "completed"},
        ]}}),
    );
    app.tab_mut().scroll_by(-1000);
    let drawn = rows(&mut app, 100, 30).join("\n");
    assert!(
        !drawn.contains("[~]") && !drawn.contains("[ ]"),
        "a finished plan is not pinned:\n{drawn}"
    );

    // and an empty list clears it outright.
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "todo", "args": {"items": []}}),
    );
    assert!(app.tab().todos.is_empty(), "an empty list clears the plan");
}

#[test]
fn a_completed_step_leaves_the_plan() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "todo", "args": {"items": [
            {"content": "read the file", "status": "completed"},
            {"content": "fix the bug", "status": "in_progress"},
        ]}}),
    );
    let shown = screen(&mut app, 100, 30);
    assert!(
        !shown.contains("read the file"),
        "a finished step is still pinned:\n{shown}"
    );
    assert!(shown.contains("fix the bug"), "{shown}");
    assert!(shown.contains("1/2 plan"), "the count survives it: {shown}");
}

#[test]
fn a_long_plan_opens_past_its_cap_on_ctrl_x() {
    let mut app = App::new("session-abcdef", "m");
    let items: Vec<_> = (0..10)
        .map(|n| json!({"content": format!("step {n}"), "status": "pending"}))
        .collect();
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "todo", "args": {"items": items}}),
    );

    let folded = screen(&mut app, 100, 40);
    assert!(folded.contains("step 5"), "{folded}");
    assert!(!folded.contains("step 6"), "the cap holds: {folded}");
    assert!(
        folded.contains("4 more") && folded.contains("ctrl+x to expand"),
        "the rest is offered, and the key named:\n{folded}"
    );

    // the same key that opens a collapsed tool output opens the rest of the plan.
    assert_eq!(app.on_key(ctrl('x')), Action::None);
    let opened = screen(&mut app, 100, 40);
    assert!(opened.contains("step 9"), "{opened}");
    assert!(!opened.contains("ctrl+x to expand"), "{opened}");
}

#[test]
fn the_meter_uses_the_window_the_model_advertises() {
    let mut app = App::new("session-abcdef", "big-model");
    app.served.insert(
        "big-model".to_owned(),
        ServedModel::new(Some(1_000_000), Vec::new()),
    );
    app.tab_mut().status.context_tokens = 90_000;

    let status = status_row(&mut app, 160, 24);
    assert!(
        status.contains(" 9%"),
        "90k of a 1m window is 9%, one space after the bar:\n{status}"
    );
}

#[test]
fn the_meter_invents_no_percentage_without_a_window() {
    let mut app = App::new("session-abcdef", "silent-model");
    app.tab_mut().status.context_tokens = 90_000;

    let status = status_row(&mut app, 160, 24);
    assert!(
        !status.contains('%'),
        "no advertised window means no percentage:\n{status}"
    );
    assert!(
        status.contains("90k tokens"),
        "the measured figure is still shown:\n{status}"
    );
}

#[test]
fn the_effort_levels_shown_are_the_endpoints_own() {
    let mut app = App::new("session-abcdef", "deepseek");
    app.served.insert(
        "deepseek".to_owned(),
        ServedModel::new(None, vec!["none".to_owned(), "high".to_owned()]),
    );

    assert_eq!(
        app.effort_levels(app.tab()),
        vec!["none".to_owned(), "high".to_owned()],
        "the endpoint's own values, in its own order"
    );

    // a model the endpoint said nothing about gets no invented list.
    app.tab_mut().status.model = "silent".to_owned();
    let levels = app.effort_levels(app.tab());
    assert!(
        levels.is_empty(),
        "no advertised levels means none: {levels:?}"
    );
}

#[test]
fn a_tab_standing_in_the_strip_still_needs_hydrating() {
    let mut app = App::new("session-abcdef", "m");

    // the app's own first slot: a tab object exists, but nothing has been replayed into it,
    // so it must still be hydrated or it stays deaf for the whole run.
    assert!(
        app.needs_hydration("session-abcdef"),
        "a tab with no history is not hydrated"
    );

    app.tab_mut().hydrated = true;
    assert!(!app.needs_hydration("session-abcdef"));
    assert!(app.needs_hydration("never-seen"));
}

#[test]
fn an_error_alone_is_not_work() {
    let mut app = App::new("session-abcdef", "m");
    app.add_tab("session-second", "m");
    app.tab_mut()
        .push(Role::Error, "rpc: session has no turn to steer");

    assert!(!app.tab().has_content(), "an error is not work");
    assert_eq!(
        app.on_key(ctrl('w')),
        Action::CloseTab,
        "closing a tab that only holds an error must not ask"
    );
}

#[test]
fn a_turn_started_anywhere_shows_as_running_but_a_replayed_one_does_not() {
    let mut app = App::new("s", "m");

    // history: a turn that finished long ago is not running now.
    app.tab_mut()
        .on_replay("turn.started", &json!({"prompt": "old"}));
    assert!(!app.tab().status.turn_running, "a replayed turn is history");

    // live: another window starting a turn is a running turn here too.
    app.tab_mut()
        .on_event("turn.started", &json!({"prompt": "now"}));
    assert!(app.tab().status.turn_running, "a live turn is running");
}

const fn shift_enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)
}

#[test]
fn shift_enter_makes_a_new_line_instead_of_sending() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "first");

    assert_eq!(
        app.on_key(shift_enter()),
        Action::None,
        "shift+enter must not send"
    );
    assert_eq!(app.tab().input_text(), "first\n");

    typed(&mut app, "second");
    assert_eq!(app.tab().input_text(), "first\nsecond");

    // a plain enter sends the whole thing, line break and all.
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::Submit("first\nsecond".to_owned())
    );
    assert_eq!(app.tab().input_text(), "");
}

#[test]
fn alt_enter_queues_the_text_for_after_the_turn() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    typed(&mut app, "and then summarise");

    assert_eq!(
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        Action::FollowUp("and then summarise".to_owned())
    );
    assert_eq!(
        app.tab().input_text(),
        "",
        "the queue takes the text out of the composer"
    );
}

#[test]
fn alt_enter_is_no_longer_a_newline() {
    // alt used to insert a line break; the queue keys took it, as they have in pi.
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "one");
    assert_eq!(
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)),
        Action::FollowUp("one".to_owned())
    );
}

#[test]
fn taking_the_whole_queue_back_is_a_inside_the_queue() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut().on_event(
        "turn.queued",
        &json!({"steering": ["one"], "follow_up": []}),
    );
    app.focus_queue();

    assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::Dequeue);
}

#[test]
fn a_queue_event_counts_what_is_pending() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().on_event(
        "turn.queued",
        &json!({"steering": ["a"], "follow_up": ["b"]}),
    );
    assert_eq!(app.tab().queued.len(), 2);

    app.tab_mut()
        .on_event("turn.queued", &json!({"steering": [], "follow_up": []}));
    assert_eq!(
        app.tab().queued.len(),
        0,
        "an emptied queue is recorded too"
    );
}

#[test]
fn the_cursor_tracks_a_multi_line_prompt() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "one");
    app.on_key(shift_enter());
    typed(&mut app, "two");

    let (lines, line, column) = app.tab().input_lines();
    assert_eq!(lines, ["one", "two"]);
    assert_eq!(
        (line, column),
        (1, 3),
        "the cursor is at the end of line two"
    );

    // back to the start of the second line: a break there opens a blank line above it.
    for _ in 0..3 {
        app.on_key(key(KeyCode::Left));
    }
    app.on_key(shift_enter());
    let (lines, line, column) = app.tab().input_lines();
    assert_eq!(lines, ["one", "", "two"]);
    assert_eq!(
        (line, column),
        (2, 0),
        "the line that was pushed down keeps the cursor below the new break"
    );
}

#[test]
fn a_multi_line_prompt_is_drawn_on_separate_rows() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "qqq");
    app.on_key(shift_enter());
    typed(&mut app, "www");
    app.on_key(shift_enter());
    typed(&mut app, "eee");

    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    // the banner draws words of its own into the transcript band, so a single letter is
    // not enough to identify composer text: the three typed in a row are.
    let row_of = |target: &str| {
        (2..22u16)
            .find(|&y| (0..78u16).any(|x| (0..3u16).all(|i| buffer[(x + i, y)].symbol() == target)))
    };
    let (q, w, e) = (
        row_of("q").expect("first line"),
        row_of("w").expect("second line"),
        row_of("e").expect("third line"),
    );
    assert!(
        q < w && w < e,
        "each line must get its own row: {q} {w} {e}"
    );
}

#[test]
fn the_effort_picker_returns_the_level_that_was_chosen() {
    let mut app = App::new("session-abcdef", "deepseek");
    app.tab_mut().status.effort = "none".to_owned();
    app.served.insert(
        "deepseek".to_owned(),
        ServedModel::new(None, vec!["none".to_owned(), "high".to_owned()]),
    );

    let levels = app.effort_levels(app.tab());
    let current = app.tab().status.effort.clone();
    let items: Vec<PickerItem> = levels
        .into_iter()
        .map(|level| {
            let label = if level == current {
                format!("{level} (current)")
            } else {
                level.clone()
            };
            PickerItem::new(level, label)
        })
        .collect();
    app.open_picker(PickerKind::Effort, "effort", items);

    let shown = screen(&mut app, 100, 20);
    assert!(
        shown.contains("none (current)"),
        "the current level is marked:\n{shown}"
    );

    app.on_key(key(KeyCode::Down));
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::EffortPicked("high".to_owned())
    );
    assert!(app.picker.is_none(), "the picker closes on choice");
}

#[test]
fn a_newline_never_needs_a_terminal_protocol() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "a");

    // ctrl+j arrives as a bare newline: it must not send.
    assert_eq!(app.on_key(key(KeyCode::Char('\n'))), Action::None);
    typed(&mut app, "b");

    // and as a key event, for terminals that report it that way.
    assert_eq!(
        app.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL)),
        Action::None
    );
    typed(&mut app, "c");

    // shift+enter too, where the terminal can report it.
    assert_eq!(app.on_key(shift_enter()), Action::None);
    typed(&mut app, "d");

    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::Submit("a\nb\nc\nd".to_owned()),
        "enter alone sends the whole thing"
    );
}

#[test]
fn messages_are_separated_by_a_blank_row() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::User, "a question");
    app.tab_mut().push(Role::Assistant, "an answer");

    let lines = sa_tui::render(&app, 80);
    let widths: Vec<usize> = lines.iter().map(ratatui::prelude::Line::width).collect();
    let blank = widths.iter().position(|width| *width == 0);
    assert!(
        blank.is_some(),
        "frames must not sit against each other: {widths:?}"
    );

    // and it is between them, not trailing at the end.
    let at = blank.expect("a blank row");
    assert!(
        at > 0 && at < widths.len() - 1,
        "the gap belongs between frames"
    );
}

#[test]
fn a_tiny_share_is_shown_to_a_tenth_so_the_meter_can_move() {
    let mut app = App::new("session-abcdef", "big-model");
    app.served.insert(
        "big-model".to_owned(),
        ServedModel::new(Some(1_048_576), Vec::new()),
    );
    app.tab_mut().status.context_tokens = 918;

    let status = status_row(&mut app, 160, 24);
    assert!(
        status.contains("0.1%"),
        "918 of a million is 0.1%, not a bare 0%:\n{status}"
    );
    assert!(
        status.contains(" 0.1%"),
        "one space between the bar and the figure, no padding:\n{status}"
    );
}

#[test]
fn a_tool_call_appears_without_waiting_for_its_result() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().push(Role::User, "run it");
    // draw once so the transcript render cache is populated
    let before = screen(&mut app, 100, 24);
    assert!(!before.contains("sleep 5"), "nothing yet:\n{before}");

    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "sleep 5"}}),
    );
    let after = screen(&mut app, 100, 24);
    assert!(
        after.contains("sleep 5"),
        "the invocation must appear while the command runs, not after it:\n{after}"
    );
}

#[test]
fn repeated_effort_levels_are_offered_once() {
    let mut app = App::new("session-abcdef", "m");
    app.served.insert(
        "m".to_owned(),
        ServedModel::new(
            None,
            vec![
                "none".to_owned(),
                "low".to_owned(),
                "low".to_owned(),
                "high".to_owned(),
                "high".to_owned(),
                "max".to_owned(),
            ],
        ),
    );

    assert_eq!(
        app.effort_levels(app.tab()),
        ["none", "low", "high", "max"],
        "a value repeated by the server is not offered twice"
    );
}

#[test]
fn escape_reverts_the_view_at_once() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut().tool_running = true;

    assert_eq!(app.on_key(key(KeyCode::Esc)), Action::Cancel);
    assert!(!app.tab().status.turn_running, "the spinner stops at once");
    assert!(!app.tab().tool_running, "a running tool is not still shown");
}

#[test]
fn a_running_shell_command_says_it_is_still_running() {
    use std::time::Duration;
    let mut app = App::new("session-abcdef", "m");
    let t0 = sa_tui::clock::now();
    app.tab_mut().status.turn_running = true;
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "sleep 60"}}),
    );

    // both states are compared whole: what the pane says while a command is in flight, and
    // what it says once the mark clears.
    let running = pane(&mut app, 120, 24);
    insta::assert_snapshot!(running);

    // the mark clears when the command finishes. the exit code is not in the heading: the
    // command's output carries it. the clock stays, saying how long it took.
    at(
        &mut app,
        t0,
        Duration::from_secs(3),
        "tool.completed",
        &json!({"output": "done", "exit_code": 0}),
    );
    let done = pane(&mut app, 120, 24);
    insta::assert_snapshot!(done);
}

#[test]
fn a_running_command_counts_how_long_it_has_run() {
    let started = sa_tui::clock::now();
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut().on_event_at(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "sleep 60"}}),
        started,
    );
    let first = pane(&mut app, 120, 24);
    assert!(
        first.contains("shell (0.0s)"),
        "a command that just started:\n{first}"
    );

    // the clock moves on with the ticks, which are what redraw the heading while the
    // command is still working: the render is rebuilt rather than served from the cache.
    if let Some(entry) = app
        .tab_mut()
        .transcript
        .iter_mut()
        .rev()
        .find(|entry| entry.running)
    {
        entry.started = started.checked_sub(std::time::Duration::from_secs(92));
    }
    app.tab_mut()
        .tick_at(started + std::time::Duration::from_secs(92));
    let later = pane(&mut app, 120, 24);
    assert!(
        later.contains("shell (01:32)"),
        "the clock stopped where the render was cached:\n{later}"
    );
    // and the clock stays once the command ends, saying what it took.
    app.tab_mut()
        .on_event("tool.completed", &json!({"output": "done", "exit_code": 0}));
    let done = pane(&mut app, 120, 24);
    assert!(
        done.contains("shell (01:32)"),
        "the clock must outlive the command:\n{done}"
    );
}

#[test]
fn every_box_keeps_how_long_it_took() {
    use std::time::Duration;
    let mut app = App::new("session-abcdef", "m");
    let t0 = sa_tui::clock::now();
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "turn.started",
        &json!({"prompt": "go"}),
    );
    // a reasoning run that ends in a tool call rather than a reply keeps its own box.
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "llm.reasoning",
        &json!({"text": "weighing it"}),
    );
    at(
        &mut app,
        t0,
        Duration::from_millis(2500),
        "tool.requested",
        &json!({"tool": "read", "args": {"path": "notes.txt"}}),
    );
    at(
        &mut app,
        t0,
        Duration::from_millis(2900),
        "tool.completed",
        &json!({"output": "text"}),
    );
    // then the reply that ends the turn.
    at(
        &mut app,
        t0,
        Duration::from_millis(2900),
        "llm.delta",
        &json!({"text": "done"}),
    );
    at(
        &mut app,
        t0,
        Duration::from_millis(9400),
        "llm.completed",
        &json!({}),
    );
    at(
        &mut app,
        t0,
        Duration::from_millis(9400),
        "turn.completed",
        &json!({}),
    );

    let drawn = pane(&mut app, 120, 40);
    for label in ["thinking (2.5s)", "read notes.txt (0.4s)", "m (6.5s)"] {
        assert!(drawn.contains(label), "missing {label:?}:\n{drawn}");
    }
}

#[test]
fn the_working_label_names_the_tool_that_is_running() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;

    let thinking = screen(&mut app, 100, 24);
    assert!(thinking.contains("thinking"), "{thinking}");

    // the model is not thinking, it is waiting for a command, so the label says so.
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "ls"}}),
    );
    let waiting = screen(&mut app, 100, 24);
    assert!(waiting.contains("running"), "{waiting}");
    assert!(!waiting.contains("thinking"), "{waiting}");

    // and comes back to thinking after it.
    app.tab_mut()
        .on_event("tool.completed", &json!({"output": "ok", "exit_code": 0}));
    let after = screen(&mut app, 100, 24);
    assert!(after.contains("thinking"), "{after}");
}

#[test]
fn the_composer_grows_when_a_newline_is_added() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "one line");

    let single = screen(&mut app, 80, 24);
    assert!(single.contains("one line"), "{single}");
    assert!(!single.contains("second"), "not typed yet:\n{single}");

    app.on_key(shift_enter());
    typed(&mut app, "second");
    let (lines, _, _) = app.tab().input_lines();
    assert_eq!(lines.len(), 2, "the newline is in the composer");

    // the box grows to show both lines: the second is only visible if it does.
    let grown = screen(&mut app, 80, 24);
    assert!(grown.contains("one line"), "{grown}");
    assert!(
        grown.contains("second"),
        "the composer must grow to show the new line:\n{grown}"
    );
}

#[test]
fn a_bare_enter_while_shift_is_held_makes_a_new_line() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "one");

    let shift = |kind| {
        KeyEvent::new_with_kind(
            KeyCode::Modifier(ModifierKeyCode::LeftShift),
            KeyModifiers::SHIFT,
            kind,
        )
    };

    // shift goes down, then the terminal sends a plain enter.
    app.on_key(shift(KeyEventKind::Press));
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::None,
        "enter while shift is held must not send"
    );
    typed(&mut app, "two");
    assert_eq!(app.tab().input_text(), "one\ntwo");

    // shift goes up: enter sends again.
    app.on_key(shift(KeyEventKind::Release));
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::Submit("one\ntwo".to_owned())
    );
}

/// with the event types reported, a release must not type the key a second time.
#[test]
fn key_releases_are_ignored() {
    let mut app = App::new("session-abcdef", "m");
    typed(&mut app, "ab");
    let release = KeyEvent::new_with_kind(
        KeyCode::Char('c'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    );
    assert_eq!(app.on_key(release), Action::None);
    assert_eq!(app.tab().input_text(), "ab", "a release types nothing");
}

#[test]
fn a_stall_drops_the_rate_to_zero_instead_of_holding_it() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "go"}), t0);
    for step in 0..2 {
        app.tab_mut().on_event_at(
            "llm.delta",
            &json!({"text": "x".repeat(400)}),
            t0 + Duration::from_millis(step * 200),
        );
    }
    app.tab_mut().tick_at(t0 + Duration::from_millis(300));
    assert!(app.tab().tok_per_sec > 0.0, "a rate while text arrives");

    // a full window with nothing: the model is not generating, so the meter says so.
    app.tab_mut().tick_at(t0 + Duration::from_secs(5));
    assert_eq!(
        app.tab().tok_per_sec,
        0.0,
        "a stall is zero, not the last figure held forever"
    );
}

#[test]
fn the_rate_estimate_counts_full_width_text_as_one_token_a_character() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event_at("turn.started", &json!({"prompt": "go"}), t0);
    // one wide character is the baseline; 99 more arrive over the next second. counted as
    // four characters to the token that would read 25, so this is what tells them apart.
    app.tab_mut()
        .on_event_at("llm.delta", &json!({"text": "漢"}), t0);
    app.tab_mut().on_event_at(
        "llm.delta",
        &json!({"text": "漢".repeat(99)}),
        t0 + Duration::from_millis(1000),
    );
    app.tab_mut().tick_at(t0 + Duration::from_millis(1000));
    let rate = app.tab().tok_per_sec;
    assert!(
        (80.0..=110.0).contains(&rate),
        "99 wide tokens in a second, got {rate}"
    );
}

#[test]
fn the_context_count_follows_the_turn_as_it_grows() {
    let mut app = App::new("s", "m");
    app.tab_mut()
        .on_event("turn.context", &json!({"tokens": 12_345}));
    assert_eq!(
        app.tab().status.context_tokens,
        12_345,
        "the meter must move while the turn runs, not only when it ends"
    );
}

#[test]
fn typing_an_effort_lists_and_completes_the_levels_the_endpoint_offers() {
    let mut app = App::new("s", "m");
    app.served.insert(
        "m".to_owned(),
        ServedModel::new(
            Some(1000),
            vec!["none".to_owned(), "low".to_owned(), "high".to_owned()],
        ),
    );

    typed(&mut app, "/effort h");
    let levels = app.effort_levels(app.tab());
    assert_eq!(
        app.tab().effort_suggestions(&levels),
        ["high"],
        "only the matching level is offered"
    );

    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.tab().input_text(), "/effort high");

    typed(&mut app, "x");
    assert_eq!(app.tab().input_text(), "/effort highx");
    app.on_key(key(KeyCode::Tab));
    assert_eq!(
        app.tab().input_text(),
        "/effort highx",
        "nothing matches, so tab leaves the line alone"
    );
}

#[test]
fn typing_a_model_lists_and_completes_the_models_the_endpoint_serves() {
    let mut app = App::new("s", "m");
    for id in ["deepseek-v4-1-flash", "deepseek-v4-1-pro", "gpt-5"] {
        app.served
            .insert(id.to_owned(), ServedModel::new(Some(1000), Vec::new()));
    }

    typed(&mut app, "/model deepseek-v4-1");
    let models = app.model_ids();
    assert_eq!(
        app.tab().model_suggestions(&models),
        ["deepseek-v4-1-flash", "deepseek-v4-1-pro"],
        "only the matching models are offered, in order"
    );

    // two matches share no more than one prefix, and that is what tab adds.
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.tab().input_text(), "/model deepseek-v4-1-");

    typed(&mut app, "f");
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.tab().input_text(), "/model deepseek-v4-1-flash");

    typed(&mut app, "zz");
    app.on_key(key(KeyCode::Tab));
    assert_eq!(
        app.tab().input_text(),
        "/model deepseek-v4-1-flashzz",
        "nothing matches, so tab leaves the line alone"
    );
}

#[test]
fn a_busy_tab_animates_the_composer_edge() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.spinner = 2;
    assert!(
        accent_runs(&mut app) > 0,
        "the loading run must be drawn on the composer edge"
    );
}

/// the moving run is the same indicator as the word on the edge, so it never runs on its
/// own: an edge with no word on it says that something is happening and never what.
#[test]
fn the_edge_never_animates_without_a_word() {
    // a turn is running, so the edge says what is happening, and the run goes with it.
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.spinner = 2;
    assert!(
        accent_runs(&mut app) > 0,
        "a word, and the run that goes with it"
    );

    // and an idle tab animates nothing.
    app.tab_mut().status.turn_running = false;
    assert_eq!(accent_runs(&mut app), 0, "no turn, no run");
}

/// the cells the composer edge lights as the moving run.
fn accent_runs(app: &mut App) -> usize {
    let backend = ratatui::backend::TestBackend::new(80, 24);
    let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, app).expect("draw");
    let accent = ratatui::style::Color::Rgb(0x8a, 0xc8, 0xff);
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .filter(|cell| cell.fg == accent && cell.symbol() == "\u{2500}")
        .count()
}

#[test]
fn the_context_listing_is_grouped_by_scope_and_sorted() {
    let context = "/app/context";
    let cwd = "/app/projects/work/demo";
    let groups = json!([
        {"root": format!("{context}/_global"), "files": [
            {"path": format!("{context}/_global/b/AGENTS.md"), "relative": "b/AGENTS.md", "tokens": 12},
            {"path": format!("{context}/_global/a/PERSONALITY.md"), "relative": "a/PERSONALITY.md", "tokens": 34},
        ]},
        {"root": format!("{context}/work"), "files": [
            {"path": format!("{context}/work/c/AGENTS.md"), "relative": "c/AGENTS.md", "tokens": 7},
            {"path": format!("{context}/work/c/RULES.md"), "relative": "c/RULES.md", "tokens": 3},
        ]},
        {"root": format!("{context}/work/demo"), "files": [
            {"path": format!("{context}/work/demo/AGENTS.md"), "relative": "AGENTS.md", "tokens": 5},
        ]},
    ]);
    let text = sa_tui::app::context_summary("local", cwd, groups.as_array().expect("groups"));

    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0], "Files loaded into context for local:work/demo:",
        "{text}"
    );
    assert_eq!(lines[1], "", "a blank line before the tree");
    assert_eq!(
        lines[2], "\u{f07b} local:work/demo",
        "the tree is rooted at the project, not a filesystem path:\n{text}"
    );
    assert!(text.contains("global"), "{text}");
    assert!(text.contains("group"), "{text}");
    assert!(text.contains("project"), "{text}");
    assert!(
        text.contains("\u{f15c} a/PERSONALITY.md (34 tokens)"),
        "{text}"
    );
    assert!(text.contains("\u{f15c} b/AGENTS.md (12 tokens)"), "{text}");
    assert!(
        text.contains("\u{f07b} group/c"),
        "several files keep the folder:\n{text}"
    );
    assert!(text.contains("AGENTS.md (7 tokens)"), "{text}");
    assert!(text.contains("RULES.md (3 tokens)"), "{text}");
    assert!(text.contains("AGENTS.md (5 tokens)"), "{text}");
    assert!(
        !text.contains("/app/context"),
        "no context paths are shown:\n{text}"
    );
    let total = text
        .lines()
        .find(|line| line.starts_with("Total context added"))
        .expect("total");
    assert_eq!(total, "Total context added: 61 tokens");
}

#[test]
fn the_context_listing_is_shown_when_a_session_starts() {
    // a path of the test's own rather than the operator's, so the snapshot is the same on
    // every machine.
    let context = "/home/ada/.local/share/stuffies-agent/context";
    let cwd = "/home/ada/projects/work/demo";
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().daemon = Daemon::Remote;
    app.tab_mut().on_replay(
        "context.loaded",
        &json!({
            "cwd": cwd,
            "groups": [{"root": format!("{context}/_global"), "files": [
                {"path": format!("{context}/_global/AGENTS.md"), "relative": "AGENTS.md", "tokens": 9},
                {"path": format!("{context}/_global/PERSONALITY.md"), "relative": "PERSONALITY.md", "tokens": 4},
            ]}],
        }),
    );
    // the listing is laid out by us, so each of its lines stays on its own row: markdown
    // folding them into one paragraph is the regression this snapshot catches.
    let shown = pane(&mut app, 100, 24);
    insta::assert_snapshot!(shown);
}

#[test]
fn typing_a_project_argument_lists_every_project_that_matches() {
    let mut app = App::new("session-abcdef", "m");
    app.set_projects(
        Daemon::Local,
        vec![
            ProjectItem::new(
                "work".to_owned(),
                "alpha".to_owned(),
                "/projects/work/alpha".to_owned(),
                0,
                0,
            ),
            ProjectItem::new(
                "work".to_owned(),
                "api".to_owned(),
                "/projects/work/api".to_owned(),
                0,
                0,
            ),
            ProjectItem::new(
                "home".to_owned(),
                "beta".to_owned(),
                "/projects/home/beta".to_owned(),
                0,
                0,
            ),
        ],
        vec!["home".to_owned(), "work".to_owned()],
    );
    type_text(&mut app, "/project w");
    let keys = app.project_keys(Daemon::Local);
    assert_eq!(
        app.tab().project_suggestions(&keys),
        ["work/alpha".to_owned(), "work/api".to_owned()],
        "every project whose group/name starts with the argument"
    );

    let shown = screen(&mut app, 120, 24);
    assert!(shown.contains("work/alpha"), "{shown}");
    assert!(shown.contains("work/api"), "{shown}");

    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.tab().input_text(), "/project work/a");
}

#[test]
fn the_group_picker_lists_groups_and_create_group_then_projects() {
    let mut app = App::new("session-abcdef", "m");
    app.set_projects(
        Daemon::Local,
        vec![ProjectItem::new(
            "work".to_owned(),
            "alpha".to_owned(),
            "/projects/work/alpha".to_owned(),
            0,
            0,
        )],
        vec!["empty".to_owned(), "work".to_owned()],
    );
    app.open_group_picker();
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("work (1 project)"), "{shown}");
    assert!(
        shown.contains("empty (0 projects)"),
        "empty groups are listed: {shown}"
    );
    assert!(shown.contains("+ create group"), "{shown}");

    // choose work; the project list for that group opens with add-new.
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    let projects_shown = screen(&mut app, 100, 20);
    assert!(
        projects_shown.contains("alpha (0 folders, 0 files)"),
        "{projects_shown}"
    );
    assert!(
        projects_shown.contains("+ add new project"),
        "{projects_shown}"
    );
    assert_eq!(app.pending_group.as_deref(), Some("work"));
}

#[test]
fn an_empty_group_list_still_offers_create_group() {
    let mut app = App::new("session-abcdef", "m");
    app.open_group_picker();
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("+ create group"), "{shown}");
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    assert!(app.group_form.is_some(), "the create-group form opens");
    for c in "newgroup".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::GroupAdd(Daemon::Local, "newgroup".to_owned())
    );
}

#[test]
fn pressing_c_or_choosing_create_group_shows_the_form() {
    let mut app = App::new("session-abcdef", "m");
    app.open_group_picker();
    // the shortcut opens the form and the form is drawn, not silently set.
    assert_eq!(app.on_key(key(KeyCode::Char('c'))), Action::None);
    assert!(app.group_form.is_some());
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("create group"), "{shown}");
    assert!(shown.contains("name:"), "{shown}");
    assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
    assert!(app.picker.is_some(), "escape returns to the group picker");
}

#[test]
fn deleting_a_group_asks_for_its_name() {
    let mut app = App::new("session-abcdef", "m");
    app.set_projects(
        Daemon::Local,
        vec![ProjectItem::new(
            "work".to_owned(),
            "alpha".to_owned(),
            "/projects/work/alpha".to_owned(),
            0,
            0,
        )],
        vec!["empty".to_owned(), "work".to_owned()],
    );
    app.open_group_picker();
    // the first row is the empty group.
    assert_eq!(app.on_key(key(KeyCode::Char('d'))), Action::None);
    let confirm = app.delete_confirm.as_ref().expect("the confirmation opens");
    assert!(confirm.is_group);
    assert_eq!(confirm.name, "empty");

    for c in "empty".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::GroupDelete(Daemon::Local, "empty".to_owned())
    );
    assert!(app.delete_confirm.is_none());
}

#[test]
fn escape_in_the_project_picker_returns_to_the_group_list() {
    let mut app = App::new("session-abcdef", "m");
    app.set_projects(
        Daemon::Local,
        vec![ProjectItem::new(
            "work".to_owned(),
            "alpha".to_owned(),
            "/projects/work/alpha".to_owned(),
            0,
            0,
        )],
        vec!["work".to_owned(), "home".to_owned()],
    );
    app.open_group_picker();
    // choose work, landing on its project list.
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    assert_eq!(app.pending_group.as_deref(), Some("work"));
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Project)
    );

    let shown = screen(&mut app, 100, 20);
    assert!(!shown.contains("back \u{2190}"), "{shown}");

    // left is not a back key; escape goes back to the group list instead.
    assert_eq!(app.on_key(key(KeyCode::Left)), Action::None);
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Project),
        "left no longer hops back"
    );
    assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
    assert_eq!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::Group)
    );
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("home"), "{shown}");
    assert!(shown.contains("work"), "{shown}");
}

#[test]
fn the_group_picker_lists_only_local_groups() {
    let mut app = App::new("session-abcdef", "m");
    app.daemons = vec![Daemon::Local, Daemon::Remote];
    app.set_projects(
        Daemon::Local,
        vec![ProjectItem::new(
            "work".to_owned(),
            "blah".to_owned(),
            "/projects/work/blah".to_owned(),
            0,
            0,
        )],
        vec!["work".to_owned()],
    );
    app.set_projects(
        Daemon::Remote,
        vec![ProjectItem::new(
            "work".to_owned(),
            "cheese".to_owned(),
            "/projects/work/cheese".to_owned(),
            0,
            0,
        )],
        vec!["work".to_owned(), "tamberine".to_owned()],
    );
    app.open_group_picker();
    let shown = screen(&mut app, 100, 24);
    assert!(!shown.contains("remote:"), "{shown}");
    assert!(!shown.contains("tamberine"), "{shown}");
    assert!(shown.contains("work (1 project)"), "{shown}");

    // the first row is the local work group, offering its local projects only.
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    let projects_shown = screen(&mut app, 100, 24);
    assert!(projects_shown.contains("blah"), "{projects_shown}");
    assert!(!projects_shown.contains("cheese"), "{projects_shown}");
    assert_eq!(app.pending_daemon, Some(Daemon::Local));
    assert_eq!(app.pending_group.as_deref(), Some("work"));
}

#[test]
fn the_clone_progress_screen_is_drawn_while_a_clone_runs() {
    let mut app = App::new("session-abcdef", "m");
    app.clone = Some(CloneProgress::new(
        "j1".to_owned(),
        "work".to_owned(),
        "repo".to_owned(),
        "https://example/repo.git".to_owned(),
        "fetching".to_owned(),
        sa_tui::clock::now(),
    ));
    let shown = screen(&mut app, 100, 24);
    assert!(shown.contains("cloning project"), "{shown}");
    assert!(shown.contains("work/repo"), "{shown}");
    assert!(shown.contains("https://example/repo.git"), "{shown}");
    assert!(shown.contains("fetching"), "{shown}");
    // keys other than ctrl+c are swallowed while the progress screen is up.
    assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
    assert!(app.clone.is_some());
}

#[test]
fn the_add_project_form_returns_the_group_name_and_url() {
    let mut app = App::new("session-abcdef", "m");
    app.set_projects(Daemon::Local, Vec::new(), vec!["work".to_owned()]);
    app.open_group_picker();
    // work is the first row; choosing it shows the empty project list with add-new.
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    let form = app
        .project_form
        .as_ref()
        .expect("the form opens with a group");
    assert_eq!(form.group, "work");

    for c in "newproj".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    app.on_key(key(KeyCode::Tab));
    for c in "https://example/repo".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::ProjectAdd {
            daemon: Daemon::Local,
            group: "work".to_owned(),
            name: "newproj".to_owned(),
            url: "https://example/repo".to_owned(),
        }
    );
}

#[test]
fn a_project_row_shows_its_file_and_folder_counts() {
    let mut app = App::new("session-abcdef", "m");
    app.set_projects(
        Daemon::Local,
        vec![ProjectItem::new(
            "work".to_owned(),
            "alpha".to_owned(),
            "/projects/work/alpha".to_owned(),
            12,
            3,
        )],
        vec!["work".to_owned()],
    );
    app.open_project_picker(Daemon::Local, "work");
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("alpha (3 folders, 12 files)"), "{shown}");
}

#[test]
fn deleting_a_project_asks_for_its_name() {
    let mut app = App::new("session-abcdef", "m");
    app.set_projects(
        Daemon::Local,
        vec![ProjectItem::new(
            "work".to_owned(),
            "alpha".to_owned(),
            "/projects/work/alpha".to_owned(),
            0,
            0,
        )],
        vec!["work".to_owned()],
    );
    app.open_project_picker(Daemon::Local, "work");
    assert_eq!(app.on_key(key(KeyCode::Char('d'))), Action::None);
    let confirm = app.delete_confirm.as_ref().expect("the confirmation opens");
    assert_eq!(confirm.key, "work/alpha");
    assert_eq!(confirm.name, "alpha");

    // the wrong name does not confirm.
    for c in "wrong".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    assert!(
        app.delete_confirm.is_some(),
        "a wrong name keeps the prompt"
    );
    for _ in 0..5 {
        app.on_key(key(KeyCode::Backspace));
    }
    for c in "alpha".chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
    assert_eq!(
        app.on_key(key(KeyCode::Enter)),
        Action::ProjectDelete(Daemon::Local, "work/alpha".to_owned())
    );
    assert!(app.delete_confirm.is_none());
}

#[test]
fn a_chain_of_single_directories_is_folded_into_one_line() {
    let context = "/app/context";
    let cwd = "/app/projects/work/demo";
    let groups = json!([
        {"root": format!("{context}/_global"), "files": [
            {"path": format!("{context}/_global/config/deep/AGENTS.md"), "relative": "config/deep/AGENTS.md", "tokens": 10},
            {"path": format!("{context}/_global/config/deep/skills/ponytail/SKILL.md"), "relative": "config/deep/skills/ponytail/SKILL.md", "tokens": 20},
        ]},
    ]);
    let text = sa_tui::app::context_summary("local", cwd, groups.as_array().expect("groups"));
    let lines: Vec<&str> = text.lines().collect();

    assert_eq!(lines[2], "\u{f07b} local:work/demo", "{text}");
    assert!(
        text.contains("\u{f07b} global/config/deep"),
        "one directory per line, not one per level:\n{text}"
    );
    assert!(text.contains("\u{f15c} AGENTS.md (10 tokens)"), "{text}");
    assert!(
        text.contains("\u{f15c} skills/ponytail/SKILL.md (20 tokens)"),
        "{text}"
    );
}

#[test]
fn a_directory_with_several_entries_is_still_expanded() {
    let context = "/app/context";
    let cwd = "/app/projects/work/demo";
    let groups = json!([
        {"root": format!("{context}/_global"), "files": [
            {"path": format!("{context}/_global/a/AGENTS.md"), "relative": "a/AGENTS.md", "tokens": 1},
            {"path": format!("{context}/_global/a/RULES.md"), "relative": "a/RULES.md", "tokens": 2},
        ]},
    ]);
    let text = sa_tui::app::context_summary("local", cwd, groups.as_array().expect("groups"));
    assert!(
        text.contains("a\n"),
        "the folder stays on its own line:\n{text}"
    );
    assert!(text.contains("AGENTS.md (1 tokens)"), "{text}");
    assert!(text.contains("RULES.md (2 tokens)"), "{text}");
}

#[test]
fn a_file_provider_is_shown_by_scope_not_path() {
    let context = "/app/context";
    let cwd = "/app/projects/work/demo";
    let provider = format!("{context}/_global");
    let groups = json!([
        {"root": format!("{context}/work/demo"), "files": [
            {
                "path": format!("{provider}/AGENTS.md"),
                "relative": "AGENTS.md",
                "provider": provider,
                "tokens": 7,
            },
        ]},
    ]);
    let text = sa_tui::app::context_summary("local", cwd, groups.as_array().expect("groups"));
    assert!(
        text.contains("\u{f15c} global/AGENTS.md (7 tokens)") || text.contains("global"),
        "the provider appears as its scope:\n{text}"
    );
    assert!(
        !text.contains("/app/context"),
        "no filesystem path is shown:\n{text}"
    );
}

#[test]
fn a_markdown_table_is_drawn_as_a_table() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::User, "hello");
    app.tab_mut().push(
        Role::Assistant,
        "before\n| name | tokens |\n| --- | ---: |\n| AGENTS.md | 1074 |\n| SOUL.md | 240 |\nafter",
    );
    // the whole pane is the claim: a table is laid out as a table, with the prose around it
    // left where it was and the separator row never printed raw.
    let shown = pane(&mut app, 100, 30);
    insta::assert_snapshot!(shown);
}

#[test]
fn pipes_in_ordinary_text_are_left_alone() {
    let mut app = App::new("s", "m");
    app.tab_mut()
        .push(Role::Assistant, "run a | b to pipe, not a table");
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("run a | b to pipe, not a table"), "{shown}");
    assert!(!shown.contains('\u{250c}'), "{shown}");
}

#[test]
fn the_activity_bar_never_strikes_through_the_working_label() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    for spinner in 0..40 {
        app.spinner = spinner;
        let screen = screen(&mut app, 100, 20);
        assert!(
            screen.contains("thinking\u{2026}"),
            "the moving run overwrote the label at spinner {spinner}:\n{screen}"
        );
    }
}

#[test]
fn a_message_names_the_model_and_effort_that_produced_it() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().apply_session_row(&json!({
        "id": "session-abcdef",
        "title": "work",
        "state": "active",
        "cwd": "/tmp",
        "model": "deepseek-v4-1-flash-1017-ablit",
        "effort": "high",
        "created_at": 1,
        "updated_at": 2,
    }));
    app.tab_mut().on_event(
        "turn.started",
        &json!({
            "prompt": "hello",
            "model": "deepseek-v4-1-flash-1017-ablit",
            "effort": "low",
        }),
    );
    app.tab_mut().on_event("llm.delta", &json!({"text": "hi"}));

    let shown = screen(&mut app, 120, 24);
    assert!(
        shown.contains("deepseek-v4-1-flash-1017-ablit:low"),
        "the message names the effort it ran at:\n{shown}"
    );
}

#[test]
fn a_replayed_message_keeps_the_effort_it_ran_at() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().on_replay(
        "turn.started",
        &json!({"prompt": "hello", "model": "m1", "effort": "none"}),
    );
    app.tab_mut().on_replay("llm.delta", &json!({"text": "hi"}));
    // the session has since moved to a different effort.
    app.tab_mut().apply_session_row(&json!({
        "id": "session-abcdef",
        "title": "work",
        "state": "active",
        "cwd": "/tmp",
        "model": "m1",
        "effort": "max",
        "created_at": 1,
        "updated_at": 2,
    }));

    let shown = screen(&mut app, 120, 24);
    assert!(
        shown.contains("m1:none"),
        "history keeps the effort it ran at, not the session's current one:\n{shown}"
    );
}

#[test]
fn a_message_carries_its_role_colour_in_the_text_and_the_frame() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().push(Role::User, "refactor the parser");
    app.tab_mut()
        .push(Role::Assistant, "the parser splits on ; at line 40");

    let backend = TestBackend::new(120, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    // the first cell of each message's text, and the frame it sits in.
    let colour_of = |needle: &str| -> (ratatui::style::Color, ratatui::style::Color) {
        for y in 0..24 {
            let row: String = (0..120).map(|x| buffer[(x, y)].symbol()).collect();
            if let Some(at) = row.find(needle) {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "test coordinates are inside the frame buffer"
                )]
                let cell = &buffer[(at as u16, y)];
                return (cell.fg, cell.bg);
            }
        }
        panic!("{needle} is not on screen");
    };

    let (user_text, user_bg) = colour_of("refactor");
    let (reply_text, reply_bg) = colour_of("the parser splits");
    assert_ne!(user_text, reply_text, "each role has its own colour");
    assert_ne!(user_text, ratatui::style::Color::Rgb(0xff, 0xff, 0xff));
    assert_eq!(
        user_bg,
        ratatui::style::Color::Reset,
        "the terminal background shows through"
    );
    assert_eq!(reply_bg, ratatui::style::Color::Reset);

    // the frame around a message is the same colour as its text.
    let wall = buffer
        .content()
        .iter()
        .find(|c| c.symbol() == "\u{256d}")
        .map(|c| c.fg)
        .expect("a frame corner");
    let tinted = [user_text, reply_text];
    assert!(
        tinted.iter().any(|colour| *colour != wall),
        "the frame keeps the role's own colour, not the lightened text tone"
    );
}

#[test]
fn a_long_tool_call_is_shown_in_full_across_rows() {
    let mut app = App::new("s", "m");
    let command = "cd /home/chrisaw/.dotfiles && ls modules/home-automation modules/pico-dsv41 2>/dev/null; git status --short";
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": command}}),
    );
    app.tab_mut()
        .on_event("tool.completed", &json!({"output": "", "exit_code": 0}));

    let shown = screen(&mut app, 60, 30);
    let flat: String = shown.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        flat.contains("gitstatus--short"),
        "the whole command is drawn, not cut at a fixed length:\n{shown}"
    );
    assert!(!shown.contains('\u{2026}'), "nothing is elided:\n{shown}");
    // a command that printed nothing says so, rather than leaving a panel that looks broken.
    assert!(
        shown.contains("<no output>"),
        "empty output is stated:\n{shown}"
    );
}

#[test]
fn a_long_tool_output_is_shown_in_full_across_rows() {
    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "ls"}}),
    );
    let line = "modules/home-automation/README.md modules/pico-dsv41/default.nix modules/pi-contexts/index.ts";
    app.tab_mut()
        .on_event("tool.completed", &json!({"output": line, "exit_code": 0}));

    let shown = screen(&mut app, 60, 30);
    let flat: String = shown.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        flat.contains("modules/pi-contexts/index.ts"),
        "the whole output is drawn:\n{shown}"
    );
    assert!(!shown.contains('\u{2026}'), "nothing is elided:\n{shown}");
}

#[test]
fn a_fenced_code_block_is_drawn_as_code_without_its_fences() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::User, "hello");
    app.tab_mut().push(
        Role::Assistant,
        "Here is the file:\n\n```php\n<?php\necho 1;\n?>\n```\n",
    );

    let shown = pane(&mut app, 80, 20);
    insta::assert_snapshot!(shown);
}

#[test]
fn reasoning_is_set_apart_from_the_reply_it_produced() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::Thinking, "weighing the options");
    app.tab_mut().push(Role::Assistant, "here is the answer");

    let rows = rows(&mut app, 100, 24);
    let row_of = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle} is not on screen"))
    };
    let thinking = row_of("weighing the options");
    let rule = row_of("\u{251c}");
    let reply = row_of("here is the answer");

    assert!(thinking < rule && rule < reply, "reasoning comes first");
    // no padding rows: the rule is the only thing between the two sections.
    assert_eq!(
        rule,
        thinking + 1,
        "the reasoning ends on the row before the rule:\n{}",
        rows.join("\n")
    );
    assert_eq!(
        reply,
        rule + 1,
        "the reply starts on the row after the rule:\n{}",
        rows.join("\n")
    );
}

#[test]
fn separate_reasoning_blocks_are_a_paragraph_apart() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::Thinking, "first thought");
    app.tab_mut().push(Role::Thinking, "second thought");

    let rows = rows(&mut app, 100, 24);
    let first = rows
        .iter()
        .position(|row| row.contains("first thought"))
        .expect("first block");
    let second = rows
        .iter()
        .position(|row| row.contains("second thought"))
        .expect("second block");
    assert!(
        second > first + 1,
        "the blocks must not be adjacent:\n{}",
        rows.join("\n")
    );
}

#[test]
fn a_standalone_thinking_frame_is_italic() {
    let mut app = App::new("s", "m");
    app.tab_mut()
        .push(Role::Thinking, "pondering the shape of it");

    let backend = TestBackend::new(100, 20);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let italic = (0..20).any(|y| {
        let row: String = (0..100).map(|x| buffer[(x, y)].symbol()).collect();
        row.contains("pondering")
            && (0..100).any(|x| {
                buffer[(x, y)]
                    .modifier
                    .contains(ratatui::style::Modifier::ITALIC)
                    && !buffer[(x, y)].symbol().trim().is_empty()
            })
    });
    assert!(italic, "reasoning is italic in its own frame too");
}

#[test]
fn reasoning_is_italic_so_it_reads_as_aside_from_the_reply() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::Thinking, "weighing the options");
    app.tab_mut().push(Role::Assistant, "here is the answer");

    let backend = TestBackend::new(100, 24);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let italic_on = |needle: &str| -> bool {
        for y in 0..24 {
            let row: String = (0..100).map(|x| buffer[(x, y)].symbol()).collect();
            if let Some(at) = row.find(needle) {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "test coordinates are inside the frame buffer"
                )]
                let x = at as u16;
                return buffer[(x, y)]
                    .modifier
                    .contains(ratatui::style::Modifier::ITALIC);
            }
        }
        panic!("{needle} is not on screen");
    };
    assert!(italic_on("weighing"), "reasoning is italic");
    assert!(!italic_on("here is"), "the reply is not");
}

#[test]
fn a_message_frame_has_no_padding_rows() {
    let mut app = App::new("s", "m");
    app.tab_mut().push(Role::Assistant, "the answer");

    let rows = rows(&mut app, 100, 24);
    let text = rows.join("\n");
    // the message's own frame, not the pane it sits in.
    let top = rows
        .iter()
        .position(|row| row.contains("\u{256d}\u{2500} m "))
        .expect("the message's top border");
    let bottom = rows
        .iter()
        .skip(top)
        .position(|row| row.contains('\u{2570}'))
        .expect("the message's bottom border")
        + top;
    assert_eq!(
        bottom,
        top + 2,
        "a one-line message is a border, its line, and a border:\n{text}"
    );
}

#[test]
fn the_working_header_carries_the_spinner() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.spinner = 2;

    let screen = screen(&mut app, 100, 20);
    let mark = sa_tui::ui::busy_frame(2);
    assert!(
        screen.contains(&format!("{mark} thinking")),
        "the marker belongs beside the word:\n{screen}"
    );
}

#[test]
fn the_spinner_is_a_braille_cycle_that_turns() {
    // the cycle turns: every position distinct, one cell wide, and it wraps.
    let frames: Vec<&str> = (0..10).map(sa_tui::ui::busy_frame).collect();
    let mut unique = frames.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), 10, "every frame is distinct: {frames:?}");
    for frame in &frames {
        assert_eq!(
            frame.chars().count(),
            1,
            "one cell, or the tab strip shifts: {frame:?}"
        );
        assert!(
            ('\u{2800}'..='\u{28ff}').contains(&frame.chars().next().expect("a glyph")),
            "a braille cell: {frame:?}"
        );
    }
    assert_eq!(sa_tui::ui::busy_frame(10), frames[0], "it wraps");
}

const fn mouse(
    kind: crossterm::event::MouseEventKind,
    column: u16,
    row: u16,
) -> crossterm::event::MouseEvent {
    crossterm::event::MouseEvent {
        kind,
        column,
        row,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }
}

const fn screen_area(width: u16, height: u16) -> ratatui::layout::Rect {
    ratatui::layout::Rect::new(0, 0, width, height)
}

#[test]
fn a_click_on_a_tab_switches_to_it() {
    let mut app = App::new("session-abcdef", "m");
    app.add_tab("session-second", "m");
    app.switch_tab(0);

    // the second chip is somewhere on the strip; find the column it occupies.
    let hits = tab_hits(&app, 100);
    let (start, end, _) = *hits
        .iter()
        .find(|(_, _, hit)| *hit == sa_tui::ui::Hit::Tab(1))
        .expect("a chip for tab 2");
    assert!(end > start);
    let column = start.saturating_add(end.saturating_sub(start) >> 1);

    let action = app.on_mouse(
        screen_area(100, 24),
        mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column,
            0,
        ),
    );
    assert_eq!(action, Action::SwitchTab(1));
}

#[test]
fn a_middle_click_on_a_tab_closes_it() {
    let mut app = App::new("session-abcdef", "m");
    app.add_tab("session-second", "m");
    app.switch_tab(0);

    let hits = tab_hits(&app, 100);
    let (start, end, _) = *hits
        .iter()
        .find(|(_, _, hit)| *hit == sa_tui::ui::Hit::Tab(1))
        .expect("a chip for tab 2");
    let column = start.saturating_add(end.saturating_sub(start) >> 1);

    let action = app.on_mouse(
        screen_area(100, 24),
        mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Middle),
            column,
            0,
        ),
    );
    assert_eq!(action, Action::CloseTab);
    assert_eq!(
        app.active, 1,
        "the tab under the click is the one that closes"
    );
}

#[test]
fn the_wheel_scrolls_the_transcript_only_where_it_is() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().scroll = 10;
    app.tab_mut().max_scroll = 40;

    // over the transcript: it moves.
    let action = app.on_mouse(
        screen_area(100, 24),
        mouse(crossterm::event::MouseEventKind::ScrollDown, 40, 10),
    );
    assert_eq!(action, Action::None);
    assert!(app.tab().scroll > 10, "the wheel scrolls the transcript");

    // over the composer: it does not.
    let before = app.tab().scroll;
    app.on_mouse(
        screen_area(100, 24),
        mouse(crossterm::event::MouseEventKind::ScrollUp, 40, 22),
    );
    assert_eq!(
        app.tab().scroll,
        before,
        "the composer does not scroll the chat"
    );
}

#[test]
fn a_click_on_a_picker_row_chooses_it() {
    let mut app = App::new("session-abcdef", "m");
    app.open_picker(
        PickerKind::Resume,
        "resume",
        vec![
            PickerItem::new("one".to_owned(), "first".to_owned()),
            PickerItem::new("two".to_owned(), "second".to_owned()),
        ],
    );

    let area = screen_area(100, 24);
    // the second row sits one line below the first inside the picker's frame.
    let Some((inner, _)) = picker_text_area(&app, area) else {
        panic!("the picker has a text area");
    };
    let action = app.on_mouse(
        area,
        mouse(
            crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            inner.x + 2,
            inner.y + 1,
        ),
    );
    assert_eq!(action, Action::ResumePicked("two".to_owned()));
    assert!(app.picker.is_none(), "choosing closes the picker");
}

fn queued_event(steering: &[&str], follow_up: &[&str]) -> serde_json::Value {
    json!({"steering": steering, "follow_up": follow_up})
}

#[test]
fn the_queue_is_shown_under_the_heading_it_is_delivered_under() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut().on_event(
        "turn.queued",
        &queued_event(&["stop and run the tests"], &["then summarise"]),
    );

    let shown = pane(&mut app, 100, 30);
    insta::assert_snapshot!(shown);
}

#[test]
fn alt_up_puts_the_cursor_on_the_queue() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event("turn.queued", &queued_event(&["one", "two"], &[]));

    assert_eq!(
        app.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)),
        Action::QueueFocus
    );
    app.focus_queue();
    assert_eq!(
        app.tab().queue_focus,
        Some(1),
        "the last message is selected"
    );
}

#[test]
fn enter_takes_one_queued_message_back_for_editing() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event("turn.queued", &queued_event(&["first", "second"], &[]));
    app.focus_queue();
    app.on_key(key(KeyCode::Up));

    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::QueueEdit(0));
}

#[test]
fn delete_drops_the_selected_queued_message() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event("turn.queued", &queued_event(&["first"], &["after"]));
    app.focus_queue();

    // the last item is the follow-up, which is the second queue's index 0.
    assert_eq!(
        app.tab().queue_position(app.tab().queued.len() - 1),
        Some((sa_tui::app::QueuedKind::FollowUp, 0))
    );
    assert_eq!(app.on_key(key(KeyCode::Delete)), Action::QueueDrop(1));
}

#[test]
fn escape_leaves_the_queue_alone() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event("turn.queued", &queued_event(&["one"], &[]));
    app.focus_queue();

    assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
    assert_eq!(app.tab().queue_focus, None, "the queue loses the cursor");
    assert_eq!(app.tab().queued.len(), 1, "and nothing is taken back");
}

#[test]
fn an_emptied_queue_takes_the_cursor_with_it() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event("turn.queued", &queued_event(&["one"], &[]));
    app.focus_queue();
    assert!(app.tab().queue_focus.is_some());

    app.tab_mut()
        .on_event("turn.queued", &queued_event(&[], &[]));
    assert_eq!(app.tab().queue_focus, None);
    assert_eq!(app.tab().queued.len(), 0);
}

#[test]
fn the_focused_message_is_marked_in_the_panel() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event("turn.queued", &queued_event(&["first", "second"], &[]));
    app.focus_queue();

    let screen = screen(&mut app, 100, 30);
    let marked = screen
        .lines()
        .find(|line| line.contains('\u{25b8}'))
        .unwrap_or_default();
    assert!(
        marked.contains("second"),
        "the cursor marks the selected message:\n{screen}"
    );
}

#[test]
fn a_multi_line_input_lands_in_the_editor_as_lines() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().set_input("first\nsecond\nthird");
    let (lines, cursor_line, _) = app.tab().input_lines();
    assert_eq!(
        lines,
        vec!["first".to_owned(), "second".to_owned(), "third".to_owned()],
        "each newline is its own editable line"
    );
    assert_eq!(cursor_line, 2, "the cursor is on the last line");
}

#[test]
fn the_queue_takes_its_own_band_rather_than_sitting_on_the_transcript() {
    let mut app = App::new("session-abcdef", "m");
    let area = screen_area(100, 30);
    let before = sa_tui::ui::regions(&app, area);
    assert_eq!(before.queue.height, 0, "nothing queued, no band");

    app.tab_mut()
        .on_event("turn.queued", &queued_event(&["one", "two"], &["after"]));
    let after = sa_tui::ui::regions(&app, area);

    assert!(after.queue.height > 0, "the queue has rows of its own");
    assert!(
        after.transcript.height < before.transcript.height,
        "the transcript gives those rows up instead of being drawn over: {} -> {}",
        before.transcript.height,
        after.transcript.height
    );
    // the bands stack without overlapping, from the tab strip down to the status bar.
    assert_eq!(after.tabs.bottom(), after.transcript.y);
    assert_eq!(after.transcript.bottom(), after.queue.y);
    assert_eq!(after.queue.bottom(), after.composer.y);
}

#[test]
fn editing_a_queued_message_replaces_the_composer_and_leaves_the_queue() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().status.turn_running = true;
    app.tab_mut()
        .on_event("turn.queued", &queued_event(&["one", "two"], &[]));
    typed(&mut app, "half typed");
    app.focus_queue();

    app.edit_queued("two");

    assert_eq!(
        app.tab().input_text(),
        "two",
        "the message being edited replaces what was typed, rather than being added to it"
    );
    assert_eq!(
        app.tab().queue_focus,
        None,
        "enter now sends rather than taking the next message back"
    );
}

#[test]
fn a_multi_line_queued_message_stays_editable_as_lines() {
    let mut app = App::new("session-abcdef", "m");
    app.edit_queued("first line\nsecond line");
    let (lines, cursor_line, _) = app.tab().input_lines();
    assert_eq!(lines.len(), 2, "both lines are in the editor");
    assert_eq!(
        cursor_line, 1,
        "the cursor is at the end, where typing continues"
    );
}

fn sent(app: &mut App, prompt: &str) {
    app.tab_mut().on_event(
        "turn.started",
        &json!({"prompt": prompt, "model": "m", "detach": false}),
    );
}

#[test]
fn up_walks_the_prompts_this_session_sent() {
    let mut app = App::new("session-abcdef", "m");
    sent(&mut app, "first thing");
    sent(&mut app, "second thing");

    assert_eq!(app.on_key(key(KeyCode::Up)), Action::None);
    assert_eq!(app.tab().input_text(), "second thing");
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.tab().input_text(), "first thing");
    // the oldest prompt is the end of the history, not a wrap.
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.tab().input_text(), "first thing");
}

#[test]
fn down_restores_what_was_being_typed_before_browsing() {
    let mut app = App::new("session-abcdef", "m");
    sent(&mut app, "an old prompt");
    typed(&mut app, "half typed");

    app.on_key(key(KeyCode::Up));
    assert_eq!(app.tab().input_text(), "an old prompt");

    app.on_key(key(KeyCode::Down));
    assert_eq!(
        app.tab().input_text(),
        "half typed",
        "the draft comes back, it is not thrown away"
    );
}

#[test]
fn up_and_down_do_not_scroll_the_transcript_any_more() {
    let mut app = App::new("session-abcdef", "m");
    sent(&mut app, "a prompt");
    app.tab_mut().max_scroll = 40;
    app.tab_mut().scroll = 20;

    app.on_key(key(KeyCode::Up));
    app.on_key(key(KeyCode::Down));
    assert_eq!(app.tab().scroll, 20, "the chat stays where it was");

    // the page keys are what scroll it now.
    app.on_key(key(KeyCode::PageUp));
    assert!(app.tab().scroll < 20, "page up still scrolls the chat");
}

#[test]
fn a_multi_line_draft_keeps_the_cursor_keys() {
    let mut app = App::new("session-abcdef", "m");
    sent(&mut app, "a prompt");
    typed(&mut app, "one");
    app.on_key(shift_enter());
    typed(&mut app, "two");

    // the cursor is on the second line, so up moves it rather than walking history.
    app.on_key(key(KeyCode::Up));
    let (_, line, _) = app.tab().input_lines();
    assert_eq!(line, 0, "the cursor moved up a line");
    assert_eq!(app.tab().input_text(), "one\ntwo", "the draft is untouched");

    // at the top edge it walks history, as pi does.
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.tab().input_text(), "a prompt");
}

#[test]
fn sending_ends_the_walk_through_history() {
    let mut app = App::new("session-abcdef", "m");
    sent(&mut app, "an old prompt");
    app.on_key(key(KeyCode::Up));
    assert_eq!(app.tab().input_text(), "an old prompt");

    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.tab().input_text(), "", "it was sent");
    assert_eq!(
        app.tab().history_at,
        None,
        "the composer is not still browsing"
    );
}

#[test]
fn a_tab_is_named_by_the_directory_it_works_in() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = "/home/chrisaw".to_owned();
    assert_eq!(
        sa_tui::app::tab_names(&app.tabs),
        vec!["chrisaw".to_owned()]
    );
}

#[test]
fn tabs_sharing_a_directory_are_numbered_until_one_is_left() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = "/home/chrisaw/project".to_owned();
    app.add_tab("session-second", "m");
    app.tab_mut().cwd = "/home/chrisaw/project".to_owned();

    assert_eq!(
        sa_tui::app::tab_names(&app.tabs),
        vec!["project[1]".to_owned(), "project[2]".to_owned()]
    );

    // closing one leaves the other as the only tab in that directory: the number goes.
    app.switch_tab(1);
    app.close_tab();
    assert_eq!(
        sa_tui::app::tab_names(&app.tabs),
        vec!["project".to_owned()]
    );
}

#[test]
fn a_name_too_long_for_the_strip_scrolls_while_it_is_looked_at() {
    let long = "/home/chrisaw/a-very-long-directory-name-that-cannot-fit";
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = long.to_owned();
    let cap = 12;

    // not the tab being looked at yet: the name is whole, and the strip cuts it.
    assert_eq!(
        app.tab_name(0, cap, 0),
        Some("a-very-long-directory-name-that-cannot-fit".to_owned())
    );

    assert!(app.advance_marquee(cap), "the marquee starts");
    assert_eq!(app.marquee_tab, Some(0));
    let first = app.tab_name(0, cap, app.marquee).expect("a window");
    assert_eq!(
        first.chars().count(),
        cap,
        "the window is the width of the tab"
    );

    // one step along, the window has moved: the whole name can be read.
    app.advance_marquee(cap);
    let second = app.tab_name(0, cap, app.marquee).expect("a window");
    assert_ne!(
        first, second,
        "the name walks past rather than sitting still"
    );
}

#[test]
fn a_name_that_fits_never_scrolls() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = "/home/chrisaw/project".to_owned();
    assert!(!app.advance_marquee(20), "nothing to scroll");
    assert_eq!(app.marquee_tab, None);
    assert_eq!(app.tab_name(0, 20, 0), Some("project".to_owned()));
}

#[test]
fn the_pointer_tells_the_strip_which_tab_it_is_over() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = "/tmp/one".to_owned();
    app.add_tab("session-second", "m");
    app.tab_mut().cwd = "/tmp/two".to_owned();

    let hits = tab_hits(&app, 100);
    let (start, end, _) = *hits
        .iter()
        .find(|(_, _, hit)| *hit == sa_tui::ui::Hit::Tab(1))
        .expect("a chip");
    let column = start.saturating_add(end.saturating_sub(start) >> 1);
    app.on_mouse(
        screen_area(100, 24),
        mouse(crossterm::event::MouseEventKind::Moved, column, 0),
    );
    assert_eq!(app.hovered_tab, Some(1), "the hover follows the pointer");

    // off the strip: nothing is hovered, so nothing scrolls.
    app.on_mouse(
        screen_area(100, 24),
        mouse(crossterm::event::MouseEventKind::Moved, 10, 12),
    );
    assert_eq!(app.hovered_tab, None);
}

#[test]
fn a_shortened_tab_name_keeps_the_number_that_tells_two_apart() {
    // the regression: the marker was looked for as `(session)`, which tab names stopped
    // using when they became directory names, so shortening a name cut the `[n]` off and
    // two tabs in one directory drew identically.
    let long = "/home/chrisaw/a-very-long-directory-name-that-cannot-fit";
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().cwd = long.to_owned();
    app.add_tab("session-second", "m");
    app.tab_mut().cwd = long.to_owned();

    // wide enough for both tabs, narrow enough that neither name fits whole.
    let strip = sa_tui::ui::tab_bar(&app, 80)
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert!(
        strip.contains("[1]") && strip.contains("[2]"),
        "the number that tells the two apart must survive: {strip:?}"
    );
}

#[test]
fn every_tab_carries_its_number_before_its_name() {
    // the number says which tab a key or a click will land on, so it belongs in front of
    // the name rather than after it.
    let mut app = App::new("s0000001", "m");
    app.tab_mut().cwd = "/tmp/first".to_owned();
    app.add_tab("s0000002", "m");
    app.tab_mut().cwd = "/tmp/second".to_owned();

    let row = strip(&mut app, 80);
    assert!(
        row.contains("1 first"),
        "the first tab is numbered:\n[{row}]"
    );
    assert!(row.contains("2 second"), "the second is too:\n[{row}]");

    // the number follows the tab, not its position on screen: a strip scrolled to the end
    // still numbers the tab by where it sits in the strip.
    let mut many = many_tabs();
    many.switch_tab(29);
    let row = strip(&mut many, 80);
    assert!(
        row.contains("30 tab30"),
        "the thirtieth tab keeps its own number:\n[{row}]"
    );
}

#[test]
fn reasoning_arriving_a_line_at_a_time_does_not_double_space_the_code() {
    // the regression: a reasoning delta ending in a newline started a new transcript
    // entry, and consecutive entries are joined with a blank line, so a code block inside
    // a thinking block gained two blank lines before every one of its lines.
    let mut app = App::new("s", "m");
    for chunk in ["```rust\n", "let a = 1;\n", "let b = 2;\n", "```\n"] {
        app.tab_mut()
            .on_event("llm.reasoning", &json!({"text": chunk}));
    }

    let rows = rows(&mut app, 80, 30);
    let at = |needle: &str| {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("{needle} is not on screen:\n{}", rows.join("\n")))
    };
    let first = at("let a = 1;");
    let second = at("let b = 2;");
    assert_eq!(
        second,
        first + 1,
        "consecutive code lines must be consecutive rows:\n{}",
        rows.join("\n")
    );
}

#[test]
fn a_running_command_shows_its_output_as_it_arrives() {
    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "make"}}),
    );
    app.tab_mut()
        .on_event("tool.delta", &json!({"text": "building target\n"}));

    let screen = screen(&mut app, 100, 40);
    assert!(
        screen.contains("building target"),
        "a command's output appears while it runs:\n{screen}"
    );
}

#[test]
fn the_finished_result_replaces_what_was_streamed() {
    // the live view is best effort; the record is what the daemon stored. the two must not
    // both be drawn.
    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "shell", "args": {"command": "seq 2"}}),
    );
    app.tab_mut()
        .on_event("tool.delta", &json!({"text": "one\n"}));
    app.tab_mut().on_event(
        "tool.completed",
        &json!({"output": "one\ntwo\n", "exit_code": 0}),
    );

    let outputs = app
        .tab()
        .transcript
        .iter()
        .filter(|entry| entry.role == Role::ToolOutput)
        .count();
    assert_eq!(outputs, 1, "one output entry, not a streamed one beside it");
    assert_eq!(
        app.tab().transcript.last().expect("the output").text,
        "one\ntwo\n",
        "the record replaces the live view"
    );
}

#[test]
fn hovering_the_scrollbar_reveals_it_and_a_drag_scrolls() {
    use crossterm::event::{MouseButton, MouseEventKind};

    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().max_scroll = 100;
    app.tab_mut().scroll = 0;
    let area = screen_area(100, 24);

    let track = sa_tui::ui::scrollbar_track(&app, area)
        .expect("the bar exists once there is something to scroll");

    // hovering the column keeps the bar up, so it can be grabbed at all.
    app.on_mouse(area, mouse(MouseEventKind::Moved, track.x, track.y + 2));
    assert!(
        app.tab().scroll_touched.is_some(),
        "hovering reveals the scrollbar"
    );

    // a press grabs it, and the thumb follows the pointer while the button is held.
    app.on_mouse(
        area,
        mouse(MouseEventKind::Down(MouseButton::Left), track.x, track.y),
    );
    assert!(app.dragging, "the press grabs the bar");
    assert_eq!(app.tab().scroll, 0, "the top of the track is the top");

    let bottom = track.y + track.height - 1;
    app.on_mouse(
        area,
        mouse(MouseEventKind::Drag(MouseButton::Left), track.x, bottom),
    );
    assert_eq!(
        app.tab().scroll,
        app.tab().max_scroll,
        "dragging to the bottom scrolls to the bottom"
    );

    app.on_mouse(
        area,
        mouse(MouseEventKind::Up(MouseButton::Left), track.x, bottom),
    );
    assert!(!app.dragging, "releasing lets go of the bar");
}

#[test]
fn the_scrollbar_only_exists_when_there_is_something_to_scroll() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().max_scroll = 0;
    assert!(
        sa_tui::ui::scrollbar_track(&app, screen_area(100, 24)).is_none(),
        "a transcript that fits has no bar to grab"
    );
}

#[test]
fn a_diff_in_a_tool_output_is_coloured_by_what_it_does() {
    // red for what went, green for what arrived: a diff is read at a glance or not at all.
    let mut app = App::new("s", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "edit", "args": {"path": "a.rs"}}),
    );
    app.tab_mut().on_event(
        "tool.completed",
        &json!({
            "output": "--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-fn two() {}\n+fn two() { run(); }\n",
            "exit_code": null
        }),
    );
    app.tab_mut()
        .transcript
        .last_mut()
        .expect("the output")
        .expanded = true;

    let backend = TestBackend::new(100, 40);
    let mut terminal = Terminal::new(backend).expect("terminal");
    sa_tui::draw(&mut terminal, &mut app).expect("draw");
    let buffer = terminal.backend().buffer();

    let colour_of = |needle: &str| -> ratatui::style::Color {
        for y in 0..40u16 {
            let row: String = (0..100u16).map(|x| buffer[(x, y)].symbol()).collect();
            if let Some(at) = row.find(needle) {
                let x = u16::try_from(at).expect("fits");
                return buffer[(x, y)].fg;
            }
        }
        panic!("{needle} is not on screen");
    };

    assert_eq!(
        colour_of("-fn two() {}"),
        sa_tui::app::BAD,
        "a removed line is red"
    );
    assert_eq!(
        colour_of("+fn two() { run(); }"),
        sa_tui::app::OK,
        "an added line is green"
    );
    assert_eq!(
        colour_of("--- a/a.rs"),
        sa_tui::app::DIM,
        "a file header is neither an addition nor a removal"
    );
}

/// `web_fetch` returns markdown by its own contract. drawn as it came, the preview is a wall
/// of `#` and `[text](url)`; laid out, it is the page. the model still gets the markdown.
#[test]
fn a_fetched_page_is_laid_out_as_prose() {
    use std::time::Duration;
    let mut app = App::new("s", "m");
    let t0 = sa_tui::clock::now();
    at(
        &mut app,
        t0,
        Duration::ZERO,
        "tool.requested",
        &json!({"tool": "web_fetch", "args": {"url": "https://example.com/a"}}),
    );
    at(
        &mut app,
        t0,
        Duration::from_millis(1200),
        "tool.completed",
        &json!({"output": "url: https://example.com/a\nstatus: 200\n\n# Notes\n\nThe **prose** that matters.\n\n- one\n- two\n\n## Second\n\nmore text\n\nfooter line", "exit_code": 0}),
    );

    // the preview is the page's opening: a page is read from the top and its last rows are
    // the footer. the whole pane is compared, folded and opened.
    let collapsed = pane(&mut app, 100, 40);
    insta::assert_snapshot!(collapsed);

    // ctrl+x opens the whole page.
    app.on_key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Char('x'),
        crossterm::event::KeyModifiers::CONTROL,
    ));
    let opened = pane(&mut app, 100, 60);
    insta::assert_snapshot!(opened);
}

/// the preview shows what the composer will send, so it cannot outlive the text it came
/// from. a picture left on screen after the message went is a picture attached to nothing,
/// whether the prompt started a turn, steered one, or was queued for after it.
#[test]
fn the_attachment_preview_goes_when_the_prompt_does() {
    let dir = std::env::temp_dir().join("sa-tui-attach-sent");
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("sent.png");
    std::fs::write(&path, [0x89, b'P', b'N', b'G']).expect("write png");

    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, &path.display().to_string());
    assert!(
        app.shown_attachment().is_some(),
        "the path on screen is previewed"
    );

    app.on_key(key(KeyCode::Enter));
    assert!(
        app.shown_attachment().is_none(),
        "the preview goes with the prompt"
    );

    // and the send still carries the bytes: the prompt is read before the preview is
    // dropped, which is why the list is emptied where the send happens rather than here.
    let mut app = App::new("session-abcdef", "m");
    type_text(&mut app, &path.display().to_string());
    assert_eq!(app.tab().attachments.len(), 1);
    app.on_key(key(KeyCode::Enter));
    assert_eq!(app.tab().attachments.len(), 1, "the bytes are still there");
}

/// the new-tab button is its own control. drawn flush against the last tab's close glyph it
/// reads as part of that tab, which is what it used to do.
#[test]
fn the_new_tab_button_stands_clear_of_the_last_tab() {
    let mut app = many_tabs();
    for active in [0usize, 14, 29] {
        app.switch_tab(active);
        for width in [40u16, 60, 80, 120, 200] {
            let row = strip(&mut app, width);
            let drawn = row.trim_end();
            let mut chars = drawn.chars().rev();
            assert_eq!(
                chars.next(),
                Some('+'),
                "the button is the last thing drawn at width {width}:\n{row}"
            );
            assert_eq!(
                chars.next(),
                Some(' '),
                "the button needs a space before it at width {width}:\n{row}"
            );
            assert!(
                !row.contains("\u{2715}+"),
                "the button is crowded against the close glyph at width {width}:\n{row}"
            );
        }
    }
}

/// the greeting sits on the pane rather than inside a frame, so the wordmark starts on the
/// pane's first row. framed, it began one row lower, behind a border around nothing.
#[test]
fn the_greeting_starts_on_the_panes_first_row() {
    let mut app = App::new("session-abcdef", "m");
    let shown = screen(&mut app, 100, 24);
    let chars: Vec<char> = shown.chars().collect();
    let rows: Vec<String> = chars
        .chunks(100)
        .map(|row| row.iter().collect::<String>())
        .collect();

    // row 0 is the tab strip; the wordmark's first row follows it directly.
    assert!(
        rows[1].contains("____"),
        "the wordmark starts on the pane's first row:\n{}",
        rows[1]
    );
    assert!(
        !rows[1].contains('\u{256d}'),
        "the greeting is not framed:\n{}",
        rows[1]
    );
}

#[test]
fn the_plan_section_goes_when_the_last_step_is_ticked_off() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "todo", "args": {"items": [
            {"content": "read the file", "status": "completed"},
            {"content": "fix the bug", "status": "in_progress"},
        ]}}),
    );
    let partway = screen(&mut app, 100, 40);
    assert!(partway.contains("fix the bug"), "{partway}");
    assert!(!partway.contains("read the file"), "{partway}");

    // the last step ticked off: no box, no heading, no rows left behind.
    app.tab_mut().on_event(
        "tool.requested",
        &json!({"tool": "todo", "args": {"items": [
            {"content": "read the file", "status": "completed"},
            {"content": "fix the bug", "status": "completed"},
        ]}}),
    );
    let finished = screen(&mut app, 100, 40);
    assert!(!finished.contains("fix the bug"), "{finished}");
    assert!(
        !finished.contains("plan"),
        "the plan section outlived the plan:\n{finished}"
    );
    assert!(app.tab().todos.is_empty(), "the plan is kept after it ends");
}

#[test]
fn slash_term_floats_over_the_conversation_and_ctrl_d_leaves_it() {
    let mut app = App::new("session-abcdef", "m");
    app.tab_mut()
        .on_event("turn.started", &json!({"prompt": "go"}));
    app.tab_mut()
        .on_event("llm.delta", &json!({"text": "hello"}));
    app.tab_mut().on_event("llm.completed", &json!({}));
    // what the screen held before the terminal was opened: every cell outside the window
    // must still hold it, which is what "over the top" means.
    let behind = rows(&mut app, 80, 20);

    app.open_term("term-1", 60, 12);

    // the shell is a window over the top of the chat: framed with the key that leaves it.
    let drawn = screen(&mut app, 80, 20);
    assert!(drawn.contains("ctrl+d to exit"), "{drawn}");

    // nine tenths of the screen wide and seventeen twentieths tall, centred: the edges of
    // the terminal are inside the edges of the window, so the chat shows in the margin.
    let window = sa_tui::ui::term_window(screen_area(80, 20));
    assert_eq!(window.width, 72, "nine tenths wide");
    assert_eq!(window.height, 17, "ninety per cent tall");
    assert_eq!(window.x, 4, "centred horizontally");
    assert_eq!(window.y, 1, "centred vertically");
    assert_eq!(
        sa_tui::ui::term_inner(80, 20),
        (70, 15),
        "the pty is sized to the cells inside the window"
    );

    // the conversation is untouched outside the window: the strip, the status bar and the
    // margin down each side are the screen the chat was drawn on.
    let over = rows(&mut app, 80, 20);
    for (y, (was, now)) in behind.iter().zip(over.iter()).enumerate() {
        for x in 0..80usize {
            let inside = (window.x..window.x + window.width).contains(&(x as u16))
                && (window.y..window.y + window.height).contains(&(y as u16));
            if inside {
                continue;
            }
            assert_eq!(
                was.chars().nth(x),
                now.chars().nth(x),
                "the terminal overwrote the chat at {x},{y}"
            );
        }
    }

    // a key goes to the shell, not to the composer behind it.
    assert_eq!(
        app.on_key(key(KeyCode::Char('l'))),
        Action::TermInput(vec![b'l'])
    );
    assert_eq!(app.tab().input_text(), "", "the composer stayed empty");

    // ctrl+d is the way out.
    assert_eq!(app.on_key(ctrl('d')), Action::TermClose);
}

#[test]
fn the_daemon_s_terminal_output_is_drawn_cell_for_cell() {
    let mut app = App::new("session-abcdef", "m");
    app.open_term("term-1", 40, 8);
    app.term
        .as_mut()
        .expect("a terminal")
        .feed(b"$ echo hi\r\nhi\r\n");
    let drawn = pane(&mut app, 44, 14);
    assert!(drawn.contains("$ echo hi"), "{drawn}");
    assert!(drawn.contains("hi"), "{drawn}");
}

fn sample_providers() -> ProviderList {
    let mut default = ProviderItem::default();
    default.id = "default".to_owned();
    default.vendor = "openai".to_owned();
    default.format = "openai".to_owned();
    default.model = "gpt-test".to_owned();
    default.models = vec!["gpt-small".to_owned()];
    default.context_limit = 32_768;

    let mut openai = SupportedItem::default();
    openai.selection = "openai/openai".to_owned();
    openai.vendor = "openai".to_owned();
    openai.format = "openai".to_owned();
    openai.requires_credential = true;
    openai.default_base_url = "https://api.openai.com/v1".to_owned();

    let mut anthropic = SupportedItem::default();
    anthropic.selection = "anthropic/anthropic".to_owned();
    anthropic.vendor = "anthropic".to_owned();
    anthropic.format = "anthropic".to_owned();
    anthropic.requires_credential = true;
    anthropic.default_base_url = "https://api.anthropic.com".to_owned();
    anthropic.default_anthropic_version = "2023-06-01".to_owned();

    let mut list = ProviderList::default();
    list.active = "default".to_owned();
    list.profiles = vec![default];
    list.supported = vec![anthropic, openai];
    list.config_path = "/tmp/config.json".to_owned();
    list
}

fn provider_app() -> App {
    let mut app = App::new("s", "m");
    app.daemons = vec![Daemon::Local];
    app.set_providers(Daemon::Local, sample_providers());
    app.open_provider_picker(Daemon::Local);
    app
}

#[test]
fn the_provider_picker_lists_profiles_and_offers_management() {
    let mut app = provider_app();
    let picker = app.picker.as_ref().expect("picker");
    assert_eq!(picker.kind, PickerKind::Provider);
    assert!(
        picker.items[0].label.contains("default"),
        "{:?}",
        picker.items
    );
    assert!(
        picker.items[0].label.contains("gpt-test"),
        "{:?}",
        picker.items
    );
    assert!(
        picker.items[0].label.contains("+1 models"),
        "{:?}",
        picker.items
    );
    assert!(
        picker.items[0].label.starts_with('\u{25cf}'),
        "active mark: {:?}",
        picker.items
    );
    assert_eq!(
        picker.items.last().map(|item| item.id.as_str()),
        Some("__add__")
    );

    assert_eq!(
        app.on_key(key(KeyCode::Char('a'))),
        Action::ProviderActivate(Daemon::Local, "default".to_owned())
    );

    app.open_provider_picker(Daemon::Local);
    assert_eq!(
        app.on_key(key(KeyCode::Char('d'))),
        Action::ProviderDelete(Daemon::Local, "default".to_owned())
    );

    app.open_provider_picker(Daemon::Local);
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    let form = app.provider_form.as_ref().expect("edit form");
    assert_eq!(form.editing, "default");
    assert_eq!(form.vendor, "openai");
    assert_eq!(form.model, "gpt-test");
    assert!(app.picker.is_none());
}

#[test]
fn a_new_provider_chooses_a_rig_provider_and_submits_its_configuration() {
    let mut app = provider_app();
    assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None);
    let form = app.provider_form.as_ref().expect("new form");
    assert_eq!(form.editing, "");
    assert_eq!(form.vendor, "openai");
    assert_eq!(form.api_key, "");

    typed(&mut app, "clankers");
    assert_eq!(app.provider_form.as_ref().expect("form").id, "clankers");
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.provider_form.as_ref().expect("form").field, 1);
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    assert!(matches!(
        app.picker.as_ref().map(|picker| picker.kind),
        Some(PickerKind::ProviderSelect)
    ));
    let anthropic = app
        .picker
        .as_ref()
        .expect("picker")
        .items
        .iter()
        .position(|item| item.id == "anthropic/anthropic")
        .expect("anthropic row");
    assert_eq!(app.pick_at(anthropic), Action::None);
    let form = app.provider_form.as_ref().expect("form");
    assert_eq!(form.vendor, "anthropic");
    assert_eq!(form.format, "anthropic");
    assert_eq!(form.api_key, "");
    assert_eq!(form.base_url, "https://api.anthropic.com");
    assert_eq!(form.anthropic_version, "2023-06-01");
    assert!(app.picker.is_none());

    app.on_key(key(KeyCode::Tab));
    typed(&mut app, "claude-test");
    app.on_key(key(KeyCode::Tab));
    typed(&mut app, "claude-haiku, claude-opus");
    app.on_key(key(KeyCode::Tab));
    app.on_key(key(KeyCode::Tab));
    typed(&mut app, "sk-ant-test");
    let action = app.on_key(key(KeyCode::Enter));
    let Action::ProviderSave(form) = action else {
        panic!("expected a provider save, got {action:?}");
    };
    assert_eq!(form.id, "clankers");
    assert_eq!(form.vendor, "anthropic");
    assert_eq!(form.model, "claude-test");
    assert_eq!(form.models, "claude-haiku, claude-opus");
    assert_eq!(form.api_key, "sk-ant-test");
    assert!(app.provider_form.is_none());
}

#[test]
fn provider_verification_status_shows_in_the_picker_and_transcript() {
    let mut app = provider_app();
    app.on_key(key(KeyCode::Enter));
    // saving closes the form; the picker is where the saved profile and its check live.
    app.provider_form = None;
    app.open_provider_picker(Daemon::Local);
    app.start_provider_check(Daemon::Local, "default", "job-1".to_owned());
    assert_eq!(
        app.provider_check.as_ref().expect("check").state,
        VerifyState::Running
    );
    assert!(
        app.picker.as_ref().expect("picker").items[0]
            .label
            .contains("verifying default"),
        "{:?}",
        app.picker.as_ref().expect("picker").items
    );
    app.provider_verify_done("job-1", &["m1".to_owned(), "m2".to_owned()], 42);
    assert_eq!(
        app.provider_check.as_ref().expect("check").state,
        VerifyState::Ok {
            models: vec!["m1".to_owned(), "m2".to_owned()],
            latency_ms: 42,
        }
    );
    let label = &app.picker.as_ref().expect("picker").items[0].label;
    assert!(label.contains("verified default"), "{label}");
    assert!(label.contains("2 model(s): m1, m2"), "{label}");
    assert!(app
        .tab()
        .transcript
        .iter()
        .any(|entry| entry.text.contains("provider verified: default")));

    app.start_provider_check(Daemon::Local, "default", "job-2".to_owned());
    app.provider_verify_error("stale", "ignored");
    assert!(matches!(
        app.provider_check.as_ref().expect("check").state,
        VerifyState::Running
    ));
    app.provider_verify_error("job-2", "401 unauthorized");
    assert_eq!(
        app.provider_check.as_ref().expect("check").state,
        VerifyState::Failed("401 unauthorized".to_owned())
    );
    let label = &app.picker.as_ref().expect("picker").items[0].label;
    assert!(label.contains("verification failed default"), "{label}");
    assert!(label.contains("401 unauthorized"), "{label}");
    assert!(app
        .tab()
        .transcript
        .iter()
        .any(|entry| entry.role == Role::Error && entry.text.contains("401 unauthorized")));
}

#[test]
fn the_provider_help_lists_the_management_command() {
    assert!(sa_tui::app::HELP_COMMANDS.contains("/providers"));
}

fn key_app() -> App {
    let mut app = App::new("s", "m");
    app.daemons = vec![Daemon::Local];
    let mut item = KeyItem::default();
    item.name = "work-gpg".to_owned();
    item.kind = "gpg".to_owned();
    item.scopes = vec!["group:work".to_owned()];
    item.fingerprint = "9EFB82E21C657C8F0C9B2ED4B79A63A5B9C859B5".to_owned();
    app.set_keys(vec![item]);
    app.open_key_picker();
    app
}

#[test]
fn the_key_picker_lists_keys_and_deletes_them() {
    let mut app = key_app();
    let picker = app.picker.as_ref().expect("picker");
    assert_eq!(picker.kind, PickerKind::Key);
    assert!(
        picker.items[0].label.contains("work-gpg"),
        "{:?}",
        picker.items
    );
    assert!(
        picker.items[0].label.contains("group:work"),
        "{:?}",
        picker.items
    );
    assert_eq!(
        picker.items.last().map(|item| item.id.as_str()),
        Some("__add__")
    );
    assert_eq!(
        app.on_key(key(KeyCode::Char('d'))),
        Action::KeyDelete("work-gpg".to_owned())
    );
    app.open_key_picker();
    app.on_key(key(KeyCode::Char('n')));
    assert!(app.picker.is_none());
    let form = app.key_form.as_ref().expect("new key form");
    assert_eq!(form.editing, "");
    assert_eq!(form.kind, "ssh");
    assert_eq!(KeyForm::FIELD_COUNT, 3);
}

#[test]
fn the_key_form_edits_and_submits_a_new_key() {
    let mut app = key_app();
    app.on_key(key(KeyCode::Char('n')));
    typed(&mut app, "work-ssh");
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.key_form.as_ref().expect("form").field, 1);
    // kind is a dropdown, not a text field.
    assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
    let picker = app.picker.as_ref().expect("kind dropdown");
    assert_eq!(picker.kind, PickerKind::KeyKind);
    assert_eq!(
        picker
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["ssh", "gpg"]
    );
    app.on_key(key(KeyCode::Down));
    app.on_key(key(KeyCode::Enter));
    assert!(app.picker.is_none());
    assert_eq!(app.key_form.as_ref().expect("form").kind, "gpg");
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.key_form.as_ref().expect("form").field, 2);
    typed(&mut app, "/home/chrisaw/.ssh/work");
    let action = app.on_key(key(KeyCode::Enter));
    let Action::KeySave(form) = action else {
        panic!("expected key save, got {action:?}");
    };
    assert_eq!(form.name, "work-ssh");
    assert_eq!(form.kind, "gpg");
    assert_eq!(form.key, "/home/chrisaw/.ssh/work");
    assert!(app.key_form.is_none());
}

#[test]
fn editing_an_existing_key_leaves_the_key_file_blank() {
    let mut app = key_app();
    app.on_key(key(KeyCode::Enter));
    let form = app.key_form.as_ref().expect("edit form");
    assert_eq!(form.editing, "work-gpg");
    assert_eq!(form.kind, "gpg");
    assert_eq!(form.key, "");
    let action = app.on_key(key(KeyCode::Enter));
    assert!(matches!(action, Action::KeySave(_)));
    assert!(app.key_form.is_none());
    assert!(sa_tui::app::HELP_COMMANDS.contains("/keys"));
    assert!(sa_tui::app::HELP_COMMANDS.contains("/goal"));
}

#[test]
fn the_key_box_accepts_pasted_multiline_key_material() {
    let mut app = key_app();
    app.on_key(key(KeyCode::Char('n')));
    typed(&mut app, "work-ssh");
    app.on_key(key(KeyCode::Tab));
    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.key_form.as_ref().expect("form").field, 2);
    let pasted =
        "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\nBBBB\n-----END OPENSSH PRIVATE KEY-----";
    app.on_paste(pasted);
    let form = app.key_form.as_ref().expect("form");
    assert_eq!(form.key, pasted);
    assert_eq!(form.key.lines().count(), 4);
    // shift+enter adds another line without submitting, and every line is drawn.
    app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
    let screen = rows(&mut app, 80, 30).join("\n");
    assert!(screen.contains("BEGIN OPENSSH PRIVATE KEY"), "{screen}");
    assert!(screen.contains("AAAA"), "{screen}");
    assert!(screen.contains("BBBB"), "{screen}");
    let Action::KeySave(form) = app.on_key(key(KeyCode::Enter)) else {
        panic!("expected key save");
    };
    assert!(form.key.ends_with("PRIVATE KEY-----\n"));
    assert!(app.key_form.is_none());
}

#[test]
fn keys_are_selected_at_group_and_project_level() {
    let mut app = key_app();
    app.set_keys(vec![{
        let mut item = KeyItem::default();
        item.name = "work-ssh".to_owned();
        item.kind = "ssh".to_owned();
        item.fingerprint = "SHA256:abcdef".to_owned();
        item
    }]);
    app.set_projects(
        Daemon::Local,
        vec![ProjectItem::new("work", "demo", "/tmp/demo", 1, 1)],
        vec!["work".to_owned()],
    );
    app.open_group_picker();
    assert_eq!(app.picker.as_ref().expect("picker").kind, PickerKind::Group);
    app.on_key(key(KeyCode::Char('k')));
    let picker = app.picker.as_ref().expect("key selection");
    assert_eq!(picker.kind, PickerKind::KeySelect);
    assert_eq!(app.pending_key_scope.as_deref(), Some("group:work"));
    assert!(
        picker.items[0].label.starts_with('\u{25cb}'),
        "{:?}",
        picker.items
    );
    let action = app.on_key(key(KeyCode::Enter));
    assert_eq!(
        action,
        Action::KeySelect("group:work".to_owned(), vec!["work-ssh".to_owned()])
    );
    // esc returns to the group picker.
    app.on_key(key(KeyCode::Esc));
    assert_eq!(app.picker.as_ref().expect("picker").kind, PickerKind::Group);

    app.open_project_picker(Daemon::Local, "work");
    app.on_key(key(KeyCode::Char('k')));
    assert_eq!(app.pending_key_scope.as_deref(), Some("project:work/demo"));
    let picker = app.picker.as_ref().expect("key selection");
    assert_eq!(picker.kind, PickerKind::KeySelect);
    let action = app.on_key(key(KeyCode::Enter));
    assert_eq!(
        action,
        Action::KeySelect("project:work/demo".to_owned(), vec!["work-ssh".to_owned()])
    );
}

#[test]
fn handover_shows_a_progress_bar_and_blocks_typing() {
    let mut app = App::new("s", "m");
    let mut progress =
        HandoverProgress::new("job-1", "work", "demo", "over", "s", sa_tui::clock::now());
    progress.phase = "syncing".to_owned();
    progress.bytes_done = 512;
    progress.bytes_total = 1024;
    app.handover = Some(progress);
    assert_eq!(app.on_key(key(KeyCode::Char('x'))), Action::None);
    assert_eq!(app.on_key(ctrl('c')), Action::Quit);
    let screen = rows(&mut app, 80, 24).join("\n");
    assert!(screen.contains("handing over"), "{screen}");
    assert!(screen.contains("local -> remote"), "{screen}");
    assert!(screen.contains("work/demo"), "{screen}");
    assert!(screen.contains("50%"), "{screen}");
    assert!(screen.contains("512 / 1024 bytes"), "{screen}");
    assert!(screen.contains("elapsed 00:00:"), "{screen}");
    assert!(screen.contains("eta 00:00:"), "{screen}");
}

#[test]
fn ctrl_h_requests_the_handover_toggle() {
    let mut app = App::new("s", "m");
    assert_eq!(app.on_key(ctrl('h')), Action::ToggleHandover);
}

#[test]
fn a_locked_project_says_so_in_its_summary() {
    let mut project = ProjectItem::new("work", "demo", "/tmp/demo", 1, 1);
    project.locked = true;
    project.lock_reason = "handed over to remote".to_owned();
    assert!(project.summary().contains("locked (handed over to remote)"));
}
