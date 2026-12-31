//! the context window and the effort levels must come from the endpoint, never from a
//! guess baked into this build.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]

use std::sync::{Arc, Mutex};

use sa_core::llm::{ModelInfo, Provider};
use sa_core::manager::{Manager, ManagerConfig};
use sa_core::store::Store;
use sa_core::test_model::{done, text, ScriptEvent, ScriptedProvider};
use serde_json::json;

fn manager_with(dir: &std::path::Path, models: Vec<ModelInfo>) -> Arc<Manager> {
    let store = Store::open(&dir.join("sa.db")).expect("store");
    let provider: Arc<dyn Provider> =
        Arc::new(ScriptedProvider::new(Vec::<Vec<ScriptEvent>>::new()));
    Arc::new(Manager::new(
        store,
        Arc::new(
            ManagerConfig::new("test-host".to_owned(), provider)
                .with_max_tokens(None)
                .with_lock_dir(dir.join("locks"))
                .with_checkpoint_dir(dir.join("checkpoints"))
                .with_spill_dir(dir.join("spill"))
                .with_projects_dir(
                    dir.parent()
                        .and_then(std::path::Path::parent)
                        .map_or_else(|| dir.to_path_buf(), std::path::Path::to_path_buf),
                )
                .with_context_dir(dir.join("context"))
                .with_turn_timeout_secs(30)
                .with_tool_timeout_secs(600)
                .with_aux_budget_secs(5)
                .with_models(Arc::new(Mutex::new(models)))
                .with_mcp(Arc::new(sa_core::mcp::Hub::empty()))
                .with_lsp(Arc::new(sa_core::lsp::Hub::new())),
        ),
    ))
}

fn manager(dir: &std::path::Path, models: Vec<ModelInfo>) -> Arc<Manager> {
    manager_with(dir, models)
}

/// the same model, with the level its endpoint defaults to.
fn model_defaulting_to(id: &str, effort: &str) -> ModelInfo {
    model(id, None, &[]).with_default_effort(effort.to_owned())
}

fn model(id: &str, context_limit: Option<u64>, efforts: &[&str]) -> ModelInfo {
    ModelInfo::new(
        id.to_owned(),
        context_limit,
        efforts.iter().map(|effort| (*effort).to_owned()).collect(),
    )
}

#[test]
fn the_window_comes_from_the_model_and_is_unknown_when_it_is_not_advertised() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), vec![model("big", Some(1_000_000), &[])]);

    assert_eq!(
        manager.context_limit("big"),
        Some(1_000_000),
        "a 1m model must report 1m, not a default"
    );
    assert_eq!(
        manager.context_limit("silent"),
        None,
        "an endpoint that says nothing means unknown, not 128k"
    );
}

#[test]
fn the_used_figure_is_the_prompt_the_provider_counted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), vec![model("big", Some(1_000_000), &[])]);
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    assert_eq!(manager.context_used(&session), None, "nothing measured yet");

    manager
        .append(
            &session,
            sa_proto::session::kinds::LLM_COMPLETED,
            &json!({"usage": {"prompt_tokens": 1234, "completion_tokens": 5}}),
        )
        .expect("append");

    assert_eq!(
        manager.context_used(&session),
        Some(1234),
        "the figure must be the provider's own count, not an estimate"
    );
}

#[test]
fn the_effort_levels_are_the_ones_the_endpoint_lists() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(
        dir.path(),
        vec![model("deepseek", Some(1_000_000), &["none", "low", "high"])],
    );

    assert_eq!(
        manager.effort_levels("deepseek"),
        vec!["none", "low", "high"],
        "the endpoint's own values, in its own order"
    );
    assert!(
        manager.effort_levels("unknown-model").is_empty(),
        "a model that advertises nothing gets no invented list"
    );
}

#[test]
fn a_turn_always_carries_an_effort_the_model_takes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(
        dir.path(),
        vec![model("deepseek", Some(1_000_000), &["none", "low", "high"])],
    );

    assert_eq!(
        manager.reasoning_effort("deepseek", Some("high")),
        "high",
        "a choice the model accepts is kept"
    );
    assert_eq!(
        manager.reasoning_effort("deepseek", Some("max")),
        "high",
        "a level the model never listed falls to the nearest it does, not to no thinking"
    );
    assert_eq!(
        manager.reasoning_effort("silent", Some("low")),
        "low",
        "a model that advertises nothing gets the choice as it stands"
    );
    assert_eq!(
        manager.reasoning_effort("silent", None),
        sa_core::manager::DEFAULT_EFFORT,
        "with no choice, the default effort is sent rather than nothing at all"
    );
}

#[test]
fn a_model_that_never_said_what_it_defaults_to_still_gets_the_default_effort() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), vec![model("m", None, &[])]);

    assert_eq!(
        manager.default_effort_for("m"),
        sa_core::manager::DEFAULT_EFFORT,
        "a silent endpoint falls back to the known-good level"
    );
    assert_eq!(
        manager.default_effort_for("unlisted"),
        sa_core::manager::DEFAULT_EFFORT,
        "a model the endpoint never listed falls back the same way"
    );
}

#[test]
fn a_session_reports_the_effort_a_turn_will_use() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), vec![model_defaulting_to("m", "medium")]);

    let created = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create");
    let row = manager
        .store()
        .get_session(&created.session_id)
        .expect("get")
        .expect("session");
    assert_eq!(
        row.effort.as_deref(),
        Some("medium"),
        "a new session records the effort its turns use"
    );

    // a session made before that was stored reports the same, so every tab shows it.
    manager
        .store()
        .set_session_effort(&created.session_id, "")
        .expect("clear");
    let listed = manager.list_sessions().expect("list");
    assert_eq!(listed[0].effort.as_deref(), Some("medium"));
}

#[test]
fn auxiliary_calls_take_the_least_effort_the_model_offers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(
        dir.path(),
        vec![model("m", None, &["none", "low", "high", "max"])],
    );

    assert_eq!(
        manager.cheapest_effort("m").as_deref(),
        Some("none"),
        "a title needs no thinking"
    );
    assert_eq!(
        manager.cheapest_effort("unknown-model"),
        None,
        "with nothing known, the server's own default applies"
    );
}

/// the context directory for a test workspace, under the manager's context root.
fn project_context(dir: &std::path::Path) -> std::path::PathBuf {
    let projects = dir
        .parent()
        .and_then(std::path::Path::parent)
        .map_or_else(|| dir.to_path_buf(), std::path::Path::to_path_buf);
    let project = sa_core::project::containing(&projects, dir).expect("project");
    dir.join("context").join(project.group).join(project.name)
}

#[test]
fn a_new_session_records_which_context_files_its_directory_provides() {
    let dir = tempfile::tempdir().expect("tempdir");
    let context = project_context(dir.path());
    std::fs::create_dir_all(&context).expect("dirs");
    std::fs::write(context.join("AGENTS.md"), "be brief").expect("write");
    std::fs::write(context.join("PERSONALITY.md"), "be dry").expect("write");
    let manager = manager(dir.path(), vec![model("big", Some(1_000_000), &[])]);
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    let (events, _) = manager
        .store()
        .events_since(&session, 0, 1000)
        .expect("events");
    let loaded = events
        .iter()
        .find(|event| event.kind == sa_proto::session::kinds::CONTEXT_LOADED)
        .expect("the session must say what it loaded");
    let groups = loaded.payload["groups"].as_array().expect("groups");
    let files: Vec<&str> = groups
        .iter()
        .flat_map(|group| group["files"].as_array().expect("files"))
        .filter_map(|file| file["path"].as_str())
        .collect();
    assert!(
        files.iter().any(|file| file.ends_with("PERSONALITY.md")),
        "soul must be listed: {files:?}"
    );
    assert!(
        files.iter().any(|file| file.ends_with("AGENTS.md")),
        "agents must be listed: {files:?}"
    );
    assert_eq!(
        loaded.payload["cwd"].as_str(),
        Some(dir.path().to_str().expect("utf8")),
        "the list belongs to the directory it came from"
    );
}

#[test]
fn changing_directory_records_the_context_for_the_new_one() {
    let first = tempfile::tempdir().expect("tempdir");
    let second = tempfile::tempdir().expect("tempdir");
    let first_context = project_context(first.path());
    let projects = first
        .path()
        .parent()
        .and_then(std::path::Path::parent)
        .map_or_else(|| first.path().to_path_buf(), std::path::Path::to_path_buf);
    let second_project =
        sa_core::project::containing(&projects, second.path()).expect("second project");
    let second_context = first
        .path()
        .join("context")
        .join(second_project.group)
        .join(second_project.name);
    std::fs::create_dir_all(&first_context).expect("dirs");
    std::fs::create_dir_all(&second_context).expect("dirs");
    std::fs::write(first_context.join("AGENTS.md"), "first").expect("write");
    std::fs::write(second_context.join("RULES.md"), "second").expect("write");
    let manager = manager(first.path(), vec![model("big", Some(1_000_000), &[])]);
    let session = manager
        .create_session(first.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    manager
        .set_cwd(&session, second.path().to_str().expect("utf8"))
        .expect("cwd");

    let (events, _) = manager
        .store()
        .events_since(&session, 0, 1000)
        .expect("events");
    let last = events
        .iter()
        .rfind(|event| event.kind == sa_proto::session::kinds::CONTEXT_LOADED)
        .expect("a second listing");
    let files: Vec<&str> = last.payload["groups"]
        .as_array()
        .expect("groups")
        .iter()
        .flat_map(|group| group["files"].as_array().expect("files"))
        .filter_map(|file| file["path"].as_str())
        .collect();
    assert!(
        files.iter().any(|file| file.ends_with("RULES.md")),
        "the new directory's files: {files:?}"
    );
    assert!(
        !files.iter().any(|file| file.ends_with("AGENTS.md")),
        "the old directory's files must not carry over: {files:?}"
    );
}

/// reasoning is streamed to the operator and never replayed, and it is most of the log.
/// counting it made a session read as many times its real size, and every turn compacted.
#[test]
fn reasoning_is_not_part_of_the_context_estimate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), vec![model("big", Some(1_000_000), &[])]);
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    manager
        .append(
            &session,
            sa_proto::session::kinds::TURN_STARTED,
            &json!({"prompt": "look at the repo"}),
        )
        .expect("append");
    for _ in 0..200 {
        manager
            .append(
                &session,
                sa_proto::session::kinds::LLM_REASONING,
                &json!({"text": "x".repeat(4000)}),
            )
            .expect("append");
    }

    let estimate = manager.estimate_tokens(&session);
    assert!(
        estimate < 100,
        "800k characters of reasoning must not read as 200k tokens: {estimate}"
    );
}

/// a window taken from seq 0 is the oldest events, which on a long session is the beginning
/// of a conversation that has moved on.
#[test]
fn the_history_window_is_the_newest_events() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), vec![model("big", Some(1_000_000), &[])]);
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;
    for n in 0..40 {
        manager
            .append(
                &session,
                sa_proto::session::kinds::TURN_STARTED,
                &json!({"prompt": format!("step {n}")}),
            )
            .expect("append");
    }

    let tail = manager.store().events_tail(&session, 5).expect("tail");
    assert_eq!(tail.len(), 5, "five events were asked for");
    assert_eq!(
        tail.last().expect("an event").payload["prompt"],
        "step 39",
        "the window ends on the newest event"
    );
    assert_eq!(
        tail.first().expect("an event").payload["prompt"],
        "step 35",
        "and starts five events back, not at the beginning"
    );
}

/// the tail is selected by count, not by what fits one wire frame: a session whose newest
/// events run past the frame budget still ends on its newest events, not its oldest.
#[test]
fn the_history_window_ignores_the_wire_page_budget() {
    let dir = tempfile::tempdir().expect("tempdir");
    let manager = manager(dir.path(), vec![model("big", Some(1_000_000), &[])]);
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;
    for n in 0..8 {
        manager
            .append(
                &session,
                sa_proto::session::kinds::LLM_COMPLETED,
                &json!({"purpose": "turn", "text": format!("{n} {}", "x".repeat(200_000))}),
            )
            .expect("append");
    }

    let tail = manager.store().events_tail(&session, 8).expect("tail");
    assert_eq!(
        tail.len(),
        8,
        "the tail is cut by count, not by the wire frame budget"
    );
    assert_eq!(
        tail.last().expect("an event").seq,
        manager.store().last_seq(&session).expect("last seq"),
        "the window ends on the newest event"
    );
}

/// the model answers the prompt it was just given: a long session whose history runs past
/// the wire frame budget still carries its recent turns, not only its first ones.
#[tokio::test]
async fn the_model_sees_the_recent_turns_of_a_long_session() {
    use sa_core::manager::NewTurn;

    let dir = tempfile::tempdir().expect("tempdir");
    let (manager, scripted) = manager_scripted(
        dir.path(),
        Vec::new(),
        vec![vec![
            text("recent answer".to_owned()),
            done("stop".to_owned(), 10, 2, 0),
        ]],
    );
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;
    // each turn contributes an event over the frame budget once expanded.
    for n in 0..8 {
        append_turn(&manager, &session, n, 200_000);
    }

    manager
        .start_turn(&NewTurn::new(&session, "the newest question"))
        .expect("turn");
    for _ in 0..200 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let seen = scripted.seen_requests();
    assert_eq!(seen.len(), 1, "one model call");
    let texts: Vec<String> = seen[0]
        .chat_history
        .iter()
        .flat_map(|message| match &**message {
            sa_core::rig_core::completion::Message::User { content } => content
                .iter()
                .filter_map(|part| match part {
                    sa_core::rig_core::completion::message::UserContent::Text(text) => {
                        Some(text.text.clone())
                    }
                    _ => None,
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert!(
        texts.iter().any(|text| text == "step 7"),
        "the last prior turn is in the model's history: {texts:?}"
    );
    assert_eq!(
        texts.last().map(String::as_str),
        Some("the newest question"),
        "and the new prompt is the last message: {texts:?}"
    );
}

/// a manager whose provider replays a script, for the calls that summarise.
fn manager_scripted(
    dir: &std::path::Path,
    models: Vec<ModelInfo>,
    script: Vec<Vec<ScriptEvent>>,
) -> (Arc<Manager>, Arc<ScriptedProvider>) {
    // in memory: these tests are about what the manager does with the log, and a file store
    // only adds a commit per append.
    let store = Store::open_in_memory().expect("store");
    let scripted = Arc::new(ScriptedProvider::new(script));
    let provider: Arc<dyn Provider> = scripted.clone();
    let manager = Arc::new(Manager::new(
        store,
        Arc::new(
            ManagerConfig::new("test-host".to_owned(), provider)
                .with_max_tokens(None)
                .with_lock_dir(dir.join("locks"))
                .with_checkpoint_dir(dir.join("checkpoints"))
                .with_spill_dir(dir.join("spill"))
                .with_projects_dir(
                    dir.parent()
                        .and_then(std::path::Path::parent)
                        .map_or_else(|| dir.to_path_buf(), std::path::Path::to_path_buf),
                )
                .with_context_dir(dir.join("context"))
                .with_turn_timeout_secs(30)
                .with_tool_timeout_secs(600)
                .with_aux_budget_secs(5)
                .with_models(Arc::new(Mutex::new(models)))
                .with_mcp(Arc::new(sa_core::mcp::Hub::empty()))
                .with_lsp(Arc::new(sa_core::lsp::Hub::new())),
        ),
    ));
    (manager, scripted)
}

fn summary_stream() -> Vec<ScriptEvent> {
    vec![
        text("earlier: the operator asked for a change and it was made.".to_owned()),
        done("stop".to_owned(), 40, 12, 0),
    ]
}

/// appends one realistic turn: a prompt, a tool call and its (large) result, so the view
/// carries enough tokens to trip the compaction threshold.
fn append_turn(
    manager: &std::sync::Arc<sa_core::manager::Manager>,
    session: &str,
    n: usize,
    output_bytes: usize,
) {
    manager
        .append(
            session,
            sa_proto::session::kinds::TURN_STARTED,
            &json!({"turn_id": format!("t{n}"), "prompt": format!("step {n}")}),
        )
        .expect("append");
    manager
        .append(
            session,
            sa_proto::session::kinds::LLM_COMPLETED,
            &json!({"turn_id": format!("t{n}"), "stop_reason": "tool_calls", "text": ""}),
        )
        .expect("append");
    manager
        .append(
            session,
            sa_proto::session::kinds::TOOL_REQUESTED,
            &json!({"call_id": format!("c{n}"), "tool": "shell", "args": {"command": "echo"}}),
        )
        .expect("append");
    manager
        .append(
            session,
            sa_proto::session::kinds::TOOL_COMPLETED,
            &json!({"call_id": format!("c{n}"), "output": "y".repeat(output_bytes)}),
        )
        .expect("append");
}

/// a compaction folds the old turns into a summary and then stops: the next turn finds
/// nothing new to fold, so it does not summarise the same range again and again.
#[tokio::test]
async fn a_compaction_folds_the_old_turns_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    // a small window, so a handful of turns trips the trigger.
    let (manager, scripted) = manager_scripted(
        dir.path(),
        vec![model("small", Some(4_000), &[])],
        vec![summary_stream(), summary_stream()],
    );
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;
    for n in 0..8 {
        append_turn(&manager, &session, n, 3_000);
    }

    let summary = manager
        .maybe_compact(&session, "small")
        .await
        .expect("compaction");
    assert!(summary.is_some(), "the window was over the trigger");

    let applied = manager
        .store()
        .last_event_of_kind(&session, &[sa_proto::session::kinds::COMPACTION_APPLIED])
        .expect("read")
        .expect("a compaction event");
    let to_seq = applied.payload["to_seq"].as_u64().expect("to_seq");
    assert!(to_seq > 0, "the folded range is not empty");
    assert_eq!(
        applied.payload["from_seq"],
        json!(1),
        "it starts at the top"
    );
    assert!(
        applied.payload["summary"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "the summary is in the event"
    );

    // nothing new to fold: the second check must not call the model again.
    let again = manager
        .maybe_compact(&session, "small")
        .await
        .expect("compaction");
    assert!(
        again.is_none(),
        "the same range must not be summarised twice"
    );
    assert_eq!(
        scripted.seen_requests().len(),
        1,
        "one summarisation, not one per turn"
    );
}

/// the folded range advances: a second compaction summarises from where the first one
/// reached, and records that, rather than claiming the whole log again.
#[tokio::test]
async fn a_second_compaction_folds_from_where_the_first_reached() {
    let dir = tempfile::tempdir().expect("tempdir");
    // a window the retained turns fit inside, so there is something to advance to: each
    // turn costs about 400 tokens against a 2000-token budget for the kept tail.
    let (manager, _scripted) = manager_scripted(
        dir.path(),
        vec![model("small", Some(4_000), &[])],
        vec![
            summary_stream(),
            summary_stream(),
            summary_stream(),
            summary_stream(),
            summary_stream(),
        ],
    );
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    let append_turns = |from: usize, to: usize| {
        for n in from..to {
            append_turn(&manager, &session, n, 8_000);
        }
    };
    append_turns(0, 9);

    manager
        .maybe_compact(&session, "small")
        .await
        .expect("compaction")
        .expect("the first compaction folds something");
    let first = manager
        .store()
        .last_event_of_kind(&session, &[sa_proto::session::kinds::COMPACTION_APPLIED])
        .expect("read")
        .expect("a compaction event");
    let first_to = first.payload["to_seq"].as_u64().expect("to_seq");
    assert_eq!(first.payload["from_seq"], json!(1), "it starts at the top");

    // more turns, then the view is over the trigger again and the next compaction has
    // somewhere new to reach.
    append_turns(9, 11);
    manager
        .maybe_compact(&session, "small")
        .await
        .expect("compaction")
        .expect("the second compaction folds the turns the first one did not");

    let second = manager
        .store()
        .last_event_of_kind(&session, &[sa_proto::session::kinds::COMPACTION_APPLIED])
        .expect("read")
        .expect("a second compaction event");
    let second_to = second.payload["to_seq"].as_u64().expect("to_seq");
    assert!(
        second_to > first_to,
        "the range advanced: {first_to} then {second_to}"
    );
    assert_eq!(
        second.payload["from_seq"],
        json!(first_to + 1),
        "it folds from where the last one reached, not from the top again"
    );
}

/// a session's cost is the whole log, not its newest events: the figure was summed over one
/// window, so a long session under-reported itself without saying so.
#[tokio::test]
async fn usage_sums_every_completed_call_in_the_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (manager, _scripted) = manager_scripted(dir.path(), Vec::new(), Vec::new());
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;

    // one more than a single read of the log returns, so the sum has to read past the first
    // page rather than stopping at it.
    let calls = sa_core::manager::USAGE_PAGE + 1;
    for _ in 0..calls {
        manager
            .append(
                &session,
                sa_proto::session::kinds::LLM_COMPLETED,
                &json!({
                    "purpose": "turn",
                    "usage": {"prompt_tokens": 2, "completion_tokens": 1, "cached_tokens": 1},
                }),
            )
            .expect("append");
    }

    let usage = manager.usage(&session).expect("usage");
    assert_eq!(
        usage.prompt_tokens,
        calls as u64 * 2,
        "every call is counted"
    );
    assert_eq!(usage.completion_tokens, calls as u64);
    assert_eq!(
        usage.cached_tokens, calls as u64,
        "the cached share is counted separately"
    );
    assert!(
        usage.cost_micros.is_none(),
        "an unpriced endpoint claims nothing"
    );
}

/// a single turn larger than the model's whole window is the one case compaction cannot
/// rescue: folding cannot make one turn smaller, so the caller is told rather than sending a
/// prompt the endpoint will reject.
#[tokio::test]
async fn one_turn_larger_than_the_window_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (manager, _scripted) = manager_scripted(
        dir.path(),
        vec![model("small", Some(100), &[])],
        vec![summary_stream()],
    );
    let session = manager
        .create_session(dir.path().to_str().expect("utf8"), None, "test")
        .expect("create")
        .session_id;
    manager
        .append(
            &session,
            sa_proto::session::kinds::TURN_STARTED,
            &json!({"prompt": "x".repeat(4_000)}),
        )
        .expect("append");

    let err = manager
        .maybe_compact(&session, "small")
        .await
        .expect_err("one turn cannot fit");
    let rendered = err.to_string();
    assert!(rendered.contains("one turn needs"), "{rendered}");
    assert!(
        rendered.contains("-32009") || rendered.contains("32009"),
        "{rendered}"
    );
}
