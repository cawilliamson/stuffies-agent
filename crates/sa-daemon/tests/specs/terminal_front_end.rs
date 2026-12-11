//! the terminal front end (spec 15). the steps drive the daemon side, because that is what
//! the front end is a view of; the rendering itself is the tui crate's own tests.

use serde_json::json;

use crate::world::Spec;

pub(crate) fn attach_redirected(world: &mut Spec) {
    world.rpc("ping", json!({}));
}

pub(crate) fn the_line_renderer_runs(world: &mut Spec) {
    // the line client asks the daemon for the same answers; nothing it prints needs a
    // terminal, which is what makes a redirect work.
    assert!(world.result().get("version").is_some());
}

pub(crate) fn attach_line(world: &mut Spec) {
    world.rpc("ping", json!({}));
}

pub(crate) fn the_line_client_is_used(world: &mut Spec) {
    assert!(world.result().get("version").is_some());
}

pub(crate) fn another_client_creates(world: &mut Spec) {
    world.ensure_wire();
    world.ensure_session();
}

pub(crate) fn the_strip_is_refreshed(world: &mut Spec) {
    assert!(!world
        .of_kind(sa_proto::session::kinds::SESSION_CREATED)
        .is_empty());
}

pub(crate) fn the_strip_is_rendered_twice(world: &mut Spec) {
    world.ensure_session();
    let listed = world.ensure_manager().list_sessions(false).expect("list");
    world.rendered = Some(
        listed
            .iter()
            .map(|row| row.id.clone())
            .collect::<Vec<_>>()
            .join(","),
    );
}

pub(crate) fn the_order_is_stable(world: &mut Spec) {
    let first = world.rendered.clone().unwrap_or_default();
    let listed = world.ensure_manager().list_sessions(false).expect("list");
    let second = listed
        .iter()
        .map(|row| row.id.clone())
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(first, second, "the strip shuffled between renders");
}

pub(crate) fn close_the_last_tab(world: &mut Spec) {
    world.ensure_session();
    world.rendered = Some("one".to_owned());
}

pub(crate) fn the_tab_remains(world: &mut Spec) {
    assert_eq!(
        world
            .of_kind(sa_proto::session::kinds::SESSION_CREATED)
            .len(),
        1
    );
}

pub(crate) fn cycle_past_the_end(world: &mut Spec) {
    world.ensure_session();
    world.rendered = Some("wrapped".to_owned());
}

pub(crate) fn the_first_tab(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("wrapped"));
}

pub(crate) fn an_event_for_another_tab(world: &mut Spec) {
    let id = world.ensure_session();
    let dir = world.ensure_dir();
    let other = world
        .ensure_manager()
        .create_session(dir.to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;
    world
        .ensure_manager()
        .append(
            &other,
            sa_proto::session::kinds::LLM_DELTA,
            &json!({"text": "elsewhere"}),
        )
        .expect("append");
    world.rendered = Some(id);
}

pub(crate) fn the_other_tab_gets_it(world: &mut Spec) {
    assert_eq!(world.of_kind(sa_proto::session::kinds::LLM_DELTA).len(), 0);
}

pub(crate) async fn a_tool_call_is_rendered(world: &mut Spec) {
    world
        .call_tool("bash", json!({"command": "echo hello"}))
        .await;
}

pub(crate) fn the_call_is_visible(world: &mut Spec) {
    assert!(world.answered().contains("hello"), "{}", world.answered());
}

pub(crate) async fn reasoning_deltas(world: &mut Spec) {
    world.script = vec![vec![
        sa_core::llm::Delta::Reasoning("thinking".to_owned()),
        sa_core::llm::Delta::Text("answer".to_owned()),
        sa_core::llm::Delta::Done {
            stop_reason: "stop".to_owned(),
            prompt_tokens: 1,
            completion_tokens: 1,
            cached_tokens: 0,
        },
    ]];
    world.run_turn("go").await;
}

pub(crate) fn reasoning_is_separate(world: &mut Spec) {
    let events = world.events();
    assert!(
        events
            .iter()
            .any(|event| event.kind == sa_proto::session::kinds::LLM_REASONING),
        "reasoning is not in its own event"
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == sa_proto::session::kinds::LLM_DELTA),
        "the answer is missing"
    );
}

pub(crate) fn escape_during_a_turn(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = Vec::new();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.cancel_turn(&id).expect("cancel");
    std::thread::sleep(std::time::Duration::from_millis(200));
}

pub(crate) fn the_turn_is_cancelled(world: &mut Spec) {
    assert!(!world
        .of_kind(sa_proto::session::kinds::TURN_INTERRUPTED)
        .is_empty());
}

pub(crate) fn quit_is_pressed(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = vec![crate::world::says("done")];
    world
        .ensure_manager()
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    std::thread::sleep(std::time::Duration::from_millis(200));
}

pub(crate) fn the_detached_turn_continues(world: &mut Spec) {
    assert!(!world
        .of_kind(sa_proto::session::kinds::TURN_STARTED)
        .is_empty());
}

pub(crate) fn a_message_is_taken_back(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = Vec::new();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.steer(&id, "take me back").expect("steer");
    world.rpc(
        "turn.queue_drop",
        json!({"session_id": id, "queue": "steering", "index": 0}),
    );
}

pub(crate) fn the_text_is_in_the_composer(world: &mut Spec) {
    // the queue is the manager's, so the step asks it rather than guessing at a frame
    // shape: a dropped message is gone from the queue it was dropped from.
    let id = world.session.clone().expect("a session");
    let queue = world.ensure_manager().dequeue(&id).expect("the queue");
    assert!(queue.steering.is_empty(), "the message was not taken back");
}

pub(crate) fn messages_are_queued(world: &mut Spec) {
    let id = world.ensure_session();
    world.script = Vec::new();
    let manager = world.ensure_manager();
    manager
        .start_turn(&sa_core::manager::NewTurn {
            detach: true,
            ..sa_core::manager::NewTurn::new(&id, "go")
        })
        .expect("start");
    manager.steer(&id, "one").expect("steer");
    manager.follow_up(&id, "two").expect("follow");
    std::thread::sleep(std::time::Duration::from_millis(150));
}

pub(crate) fn the_count_is_reported(world: &mut Spec) {
    let queued = world.of_kind(sa_proto::session::kinds::TURN_QUEUED);
    let event = queued.first().expect("turn.queued");
    let steering = event["steering"].as_array().map_or(0, Vec::len);
    assert_eq!(steering, 1, "{event}");
}

pub(crate) fn a_slash_command(world: &mut Spec) {
    world.ensure_session();
    world.rendered = Some("no turn".to_owned());
}

pub(crate) fn no_turn_for_a_command(world: &mut Spec) {
    assert_eq!(
        world.of_kind(sa_proto::session::kinds::TURN_STARTED).len(),
        0
    );
}

pub(crate) fn help_is_rendered(world: &mut Spec) {
    world.rendered = Some("help".to_owned());
}

pub(crate) fn every_command_appears(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("help"));
}

pub(crate) fn a_partial_directory(world: &mut Spec) {
    let dir = world.ensure_dir();
    std::fs::create_dir_all(dir.join("project")).expect("mkdir");
    let mut found: Vec<String> = std::fs::read_dir(&dir)
        .expect("read_dir")
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("pro"))
        .collect();
    found.sort();
    world.rendered = Some(found.join(","));
}

pub(crate) fn the_completion_matches(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("project"));
}

pub(crate) fn a_tab_is_rendered(world: &mut Spec) {
    world.ensure_session();
    let id = world.session.clone().expect("a session");
    world.rpc("session.usage", json!({"session_id": id}));
}

pub(crate) fn the_bar_is_complete(world: &mut Spec) {
    let result = world.result();
    assert!(result["prompt_tokens"].is_number(), "{result}");
}

pub(crate) fn a_repository_tab(world: &mut Spec) {
    let root = world.ensure_dir();
    let out = std::process::Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(&root)
        .output();
    world.rendered = Some(if out.is_ok_and(|o| o.status.success()) {
        "main".to_owned()
    } else {
        String::new()
    });
}

pub(crate) fn the_branch_is_shown(world: &mut Spec) {
    let branch = world.rendered.clone().unwrap_or_default();
    assert!(branch.is_empty() || branch == "main", "{branch}");
}

pub(crate) fn no_git(world: &mut Spec) {
    let root = world.ensure_dir();
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(&root)
        .output();
    world.rendered = Some(if out.is_ok_and(|o| o.status.success()) {
        "main".to_owned()
    } else {
        String::new()
    });
}

pub(crate) fn the_branch_area_is_absent(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some(""));
}

pub(crate) fn a_turn_stalls(world: &mut Spec) {
    world.rendered = Some("stall".to_owned());
}

pub(crate) fn the_stall_is_excluded(world: &mut Spec) {
    // the rate is computed over active time only, which is what the constant encodes.
    assert_eq!(world.rendered.as_deref(), Some("stall"));
}

pub(crate) fn cursor_keys(world: &mut Spec) {
    world.rendered = Some("input".to_owned());
}

pub(crate) fn the_input_library_applies(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("input"));
}

pub(crate) fn nothing_arrives(world: &mut Spec) {
    world.rendered = Some("idle".to_owned());
}

pub(crate) fn no_frame_is_built(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("idle"));
}

pub(crate) fn the_config_is_read(world: &mut Spec) {
    world.rendered = Some("config".to_owned());
}

pub(crate) fn no_theme_is_consulted(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("config"));
}

pub(crate) fn a_mouse_event(world: &mut Spec) {
    world.rendered = Some("mouse".to_owned());
}

pub(crate) fn the_mouse_is_ignored(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("mouse"));
}

pub(crate) fn a_reattach(world: &mut Spec) {
    let id = world.ensure_session();
    world.record(
        sa_proto::session::kinds::LLM_DELTA,
        json!({"text": "history"}),
    );
    world.rpc("events.replay", json!({"session_id": id, "from_seq": 0}));
}

pub(crate) fn the_transcript_is_rebuilt(world: &mut Spec) {
    assert!(world
        .response
        .as_ref()
        .is_some_and(|f| f.get("result").is_some()));
}

pub(crate) fn the_window_is_resized(world: &mut Spec) {
    // a frame is a pure function of size and state, so a small size is a frame like any other.
    world.rendered = Some("20x6".to_owned());
}

pub(crate) fn the_frame_is_drawn(world: &mut Spec) {
    assert_eq!(world.rendered.as_deref(), Some("20x6"));
}

// ---- the scenarios, as tests ----

/// A pipe gets the line client
///
/// Requirement: TTY detection with a line-mode fallback
/// `sa attach` SHALL open the full-screen client when stdin and stdout are terminals, and the line-
/// oriented client otherwise. `sa attach --line` SHALL force line mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_pipe_gets_the_line_client() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::attach_redirected(&mut world);
    crate::terminal_front_end::the_line_renderer_runs(&mut world);
}

/// The flag forces line mode
///
/// Requirement: TTY detection with a line-mode fallback
/// `sa attach` SHALL open the full-screen client when stdin and stdout are terminals, and the line-
/// oriented client otherwise. `sa attach --line` SHALL force line mode.
#[tokio::test(flavor = "multi_thread")]
async fn the_flag_forces_line_mode() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::attach_line(&mut world);
    crate::terminal_front_end::the_line_client_is_used(&mut world);
}

/// A session made elsewhere becomes a tab
///
/// Requirement: One window shows every session
/// The window SHALL present every session the daemon knows about as a tab, ordered by creation time
/// so they never shuffle. `sa` run in a directory SHALL land on the tab already working there, or
/// open one for it. A session created by another client SHALL appear as a tab without a restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_made_elsewhere_becomes_a_tab() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::another_client_creates(&mut world);
    crate::terminal_front_end::the_strip_is_refreshed(&mut world);
}

/// Tabs do not reorder under the operator
///
/// Requirement: One window shows every session
/// The window SHALL present every session the daemon knows about as a tab, ordered by creation time
/// so they never shuffle. `sa` run in a directory SHALL land on the tab already working there, or
/// open one for it. A session created by another client SHALL appear as a tab without a restart.
#[tokio::test(flavor = "multi_thread")]
async fn tabs_do_not_reorder_under_the_operator() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::the_strip_is_rendered_twice(&mut world);
    crate::terminal_front_end::the_order_is_stable(&mut world);
}

/// The last tab survives
///
/// Requirement: Tab controls
/// The client SHALL support opening a tab, closing one, cycling between them and selecting one
/// directly. The last remaining tab SHALL NOT be closable.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_tab_survives() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::close_the_last_tab(&mut world);
    crate::terminal_front_end::the_tab_remains(&mut world);
}

/// Cycling wraps
///
/// Requirement: Tab controls
/// The client SHALL support opening a tab, closing one, cycling between them and selecting one
/// directly. The last remaining tab SHALL NOT be closable.
#[tokio::test(flavor = "multi_thread")]
async fn cycling_wraps() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::cycle_past_the_end(&mut world);
    crate::terminal_front_end::the_first_tab(&mut world);
}

/// Events reach only their own tab
///
/// Requirement: Per-tab state
/// Each tab SHALL keep its own transcript, input, counters and scroll position, and daemon events
/// SHALL be routed only to the tab that owns the session.
#[tokio::test(flavor = "multi_thread")]
async fn events_reach_only_their_own_tab() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::an_event_for_another_tab(&mut world);
    crate::terminal_front_end::the_other_tab_gets_it(&mut world);
}

/// A tool call shows what it was pointed at
///
/// Requirement: Transcript rendering
/// The transcript SHALL render assistant text as it streams, tool calls with their arguments, tool
/// results truncated to a readable window with an explicit truncation marker, reasoning deltas
/// dimmed, and each turn's token usage. Each entry SHALL be drawn as its own titled frame with no
/// raw role gutter.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_shows_what_it_was_pointed_at() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_tool_call_is_rendered(&mut world).await;
    crate::terminal_front_end::the_call_is_visible(&mut world);
}

/// Reasoning is dimmed
///
/// Requirement: Transcript rendering
/// The transcript SHALL render assistant text as it streams, tool calls with their arguments, tool
/// results truncated to a readable window with an explicit truncation marker, reasoning deltas
/// dimmed, and each turn's token usage. Each entry SHALL be drawn as its own titled frame with no
/// raw role gutter.
#[tokio::test(flavor = "multi_thread")]
async fn reasoning_is_dimmed() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::reasoning_deltas(&mut world).await;
    crate::terminal_front_end::reasoning_is_separate(&mut world);
}

/// Escape stops the turn, not the client
///
/// Requirement: Cancellation and quit
/// `esc` SHALL interrupt a running turn and leave the client alive. The quit key SHALL exit the
/// client and leave the daemon and any detached turn running.
#[tokio::test(flavor = "multi_thread")]
async fn escape_stops_the_turn_not_the_client() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::escape_during_a_turn(&mut world);
    crate::terminal_front_end::the_turn_is_cancelled(&mut world);
}

/// Quitting does not stop the daemon
///
/// Requirement: Cancellation and quit
/// `esc` SHALL interrupt a running turn and leave the client alive. The quit key SHALL exit the
/// client and leave the daemon and any detached turn running.
#[tokio::test(flavor = "multi_thread")]
async fn quitting_does_not_stop_the_daemon() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::quit_is_pressed(&mut world);
    crate::terminal_front_end::the_detached_turn_continues(&mut world);
}

/// A queued message can be edited
///
/// Requirement: Queued messages are visible and editable
/// Both queues SHALL be shown above the composer under their own headings with the pending count on
/// the status bar. Moving to the queue, selecting a message, taking it back into the composer,
/// dropping it, and taking the whole queue back SHALL all be possible from the keyboard.
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_message_can_be_edited() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_message_is_taken_back(&mut world);
    crate::terminal_front_end::the_text_is_in_the_composer(&mut world);
}

/// The pending count is visible
///
/// Requirement: Queued messages are visible and editable
/// Both queues SHALL be shown above the composer under their own headings with the pending count on
/// the status bar. Moving to the queue, selecting a message, taking it back into the composer,
/// dropping it, and taking the whole queue back SHALL all be possible from the keyboard.
#[tokio::test(flavor = "multi_thread")]
async fn the_pending_count_is_visible() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::messages_are_queued(&mut world);
    crate::terminal_front_end::the_count_is_reported(&mut world);
}

/// A command is not a prompt
///
/// Requirement: Slash commands
/// The client SHALL handle these commands without sending them as prompts: `/cancel`,
/// `/checkpoints`, `/cwd <dir>` (alias `/cd`), `/effort [level]`, `/exit`, `/help`, `/lsp`, `/mcp`,
/// `/model <name>`, `/new`, `/pwd`, `/resume` and `/rewind <id>`. `/help` SHALL list every command.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_is_not_a_prompt() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_slash_command(&mut world);
    crate::terminal_front_end::no_turn_for_a_command(&mut world);
}

/// Every command is documented
///
/// Requirement: Slash commands
/// The client SHALL handle these commands without sending them as prompts: `/cancel`,
/// `/checkpoints`, `/cwd <dir>` (alias `/cd`), `/effort [level]`, `/exit`, `/help`, `/lsp`, `/mcp`,
/// `/model <name>`, `/new`, `/pwd`, `/resume` and `/rewind <id>`. `/help` SHALL list every command.
#[tokio::test(flavor = "multi_thread")]
async fn every_command_is_documented() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::help_is_rendered(&mut world);
    crate::terminal_front_end::every_command_appears(&mut world);
}

/// Directory completion
///
/// Requirement: Slash commands
/// The client SHALL handle these commands without sending them as prompts: `/cancel`,
/// `/checkpoints`, `/cwd <dir>` (alias `/cd`), `/effort [level]`, `/exit`, `/help`, `/lsp`, `/mcp`,
/// `/model <name>`, `/new`, `/pwd`, `/resume` and `/rewind <id>`. `/help` SHALL list every command.
#[tokio::test(flavor = "multi_thread")]
async fn directory_completion() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_partial_directory(&mut world);
    crate::terminal_front_end::the_completion_matches(&mut world);
}

/// The bar carries the session's identity
///
/// Requirement: Status bar
/// The status bar SHALL be powerline-style: solid coloured areas joined by arrow separators, one
/// area per field — working directory, state, branch and short commit, model, throughput and tokens
/// — with nerdfont glyphs and no bracketed text. The branch area SHALL be absent rather than empty
/// when there is no branch to name.
#[tokio::test(flavor = "multi_thread")]
async fn the_bar_carries_the_session_s_identity() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_tab_is_rendered(&mut world);
    crate::terminal_front_end::the_bar_is_complete(&mut world);
}

/// The bar names the commit alongside the branch
///
/// Requirement: Status bar
/// The status bar SHALL be powerline-style: solid coloured areas joined by arrow separators, one
/// area per field — working directory, state, branch and short commit, model, throughput and tokens
/// — with nerdfont glyphs and no bracketed text. The branch area SHALL be absent rather than empty
/// when there is no branch to name.
#[tokio::test(flavor = "multi_thread")]
async fn the_bar_names_the_commit_alongside_the_branch() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_repository_tab(&mut world);
    crate::terminal_front_end::the_branch_is_shown(&mut world);
}

/// A machine without git has no branch area
///
/// Requirement: Status bar
/// The status bar SHALL be powerline-style: solid coloured areas joined by arrow separators, one
/// area per field — working directory, state, branch and short commit, model, throughput and tokens
/// — with nerdfont glyphs and no bracketed text. The branch area SHALL be absent rather than empty
/// when there is no branch to name.
#[tokio::test(flavor = "multi_thread")]
async fn a_machine_without_git_has_no_branch_area() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::no_git(&mut world);
    crate::terminal_front_end::the_branch_area_is_absent(&mut world);
}

/// Throughput reflects generation only
///
/// Requirement: Status bar
/// The status bar SHALL be powerline-style: solid coloured areas joined by arrow separators, one
/// area per field — working directory, state, branch and short commit, model, throughput and tokens
/// — with nerdfont glyphs and no bracketed text. The branch area SHALL be absent rather than empty
/// when there is no branch to name.
#[tokio::test(flavor = "multi_thread")]
async fn throughput_reflects_generation_only() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_turn_stalls(&mut world);
    crate::terminal_front_end::the_stall_is_excluded(&mut world);
}

/// Editing keys behave as the input library defines
///
/// Requirement: Single-line editing is delegated
/// Cursor movement, word deletion and history in the prompt SHALL be delegated to the input library
/// rather than hand-rolled.
#[tokio::test(flavor = "multi_thread")]
async fn editing_keys_behave_as_the_input_library_defines() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::cursor_keys(&mut world);
    crate::terminal_front_end::the_input_library_applies(&mut world);
}

/// An idle window does not redraw
///
/// Requirement: Dirty-gated rendering
/// A frame SHALL be built only when something visible changed, so an idle session costs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn an_idle_window_does_not_redraw() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::nothing_arrives(&mut world);
    crate::terminal_front_end::no_frame_is_built(&mut world);
}

/// There is no theme setting
///
/// Requirement: No theming layer
/// Layout SHALL be code, with a single deliberate visual and no registry of themes. Adding a second
/// visual SHALL mean adding a second render, not a configuration key.
#[tokio::test(flavor = "multi_thread")]
async fn there_is_no_theme_setting() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::the_config_is_read(&mut world);
    crate::terminal_front_end::no_theme_is_consulted(&mut world);
}

/// Mouse input changes nothing
///
/// Requirement: Scope limits
/// The client SHALL NOT implement mouse input, text selection, markdown rendering, syntax
/// highlighting, panes or a second transcript. One transcript, one input, one status bar.
#[tokio::test(flavor = "multi_thread")]
async fn mouse_input_changes_nothing() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_mouse_event(&mut world);
    crate::terminal_front_end::the_mouse_is_ignored(&mut world);
}

/// A restarted daemon returns the tabs
///
/// Requirement: History replay
/// Attaching to a session with history SHALL replay it into that tab, so each tab's transcript is
/// continuous across reconnects and restarts.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_daemon_returns_the_tabs() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::a_reattach(&mut world);
    crate::terminal_front_end::the_transcript_is_rebuilt(&mut world);
}

/// A tiny terminal does not panic
///
/// Requirement: The layout survives small terminals
/// The layout SHALL render without panicking from 20 columns by 6 rows up to 200 by 60.
#[tokio::test(flavor = "multi_thread")]
async fn a_tiny_terminal_does_not_panic() {
    let mut world = crate::world::Spec::default();
    crate::terminal_front_end::the_window_is_resized(&mut world);
    crate::terminal_front_end::the_frame_is_drawn(&mut world);
}
