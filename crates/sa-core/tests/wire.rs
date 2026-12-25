//! what the model actually receives over http, against a scripted openai-compatible
//! endpoint: streaming, tool rounds, multiple turns and a long session's history.
#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockLlm, Reply};
use sa_core::llm::{ModelInfo, Provider};
use sa_core::manager::{Manager, ManagerConfig, NewTurn};
use sa_core::store::Store;
use serde_json::{json, Value};

const MODEL: &str = "wire-model";

fn manager_against(endpoint: &str, dir: &Path, context_limit: Option<u64>) -> Arc<Manager> {
    let provider = sa_core::llm::OpenAiProvider::new(endpoint, "test-token").expect("provider");
    let store = Store::open(&dir.join("sa.db")).expect("store");
    Arc::new(Manager::new(
        store,
        Arc::new(ManagerConfig {
            host_fingerprint: "test-host".to_owned(),
            provider: Arc::new(provider) as Arc<dyn Provider>,
            max_tokens: None,
            lock_dir: dir.join("locks"),
            checkpoint_dir: dir.join("checkpoints"),
            spill_dir: dir.join("spill"),
            turn_timeout_secs: 30,
            aux_budget_secs: 5,
            models: Arc::new(Mutex::new(vec![ModelInfo {
                id: MODEL.to_owned(),
                context_limit,
                effort_levels: Vec::new(),
                default_effort: None,
            }])),
            mcp: Arc::new(sa_core::mcp::Hub::empty()),
            lsp: Arc::new(sa_core::lsp::Hub::new()),
            gate: None,
        }),
    ))
}

async fn run_turn(manager: &Arc<Manager>, session: &str, prompt: &str) {
    manager
        .start_turn(&NewTurn::new(session, prompt))
        .expect("start turn");
    for _ in 0..500 {
        if manager.turn_status(session).state == "idle" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("turn did not finish");
}

fn session(manager: &Arc<Manager>, dir: &Path) -> String {
    manager
        .create_session(&dir.display().to_string(), Some("wire".to_owned()), "test")
        .expect("create session")
        .session_id
}

fn roles(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn message_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn texts_by_role(body: &Value, role: &str) -> Vec<String> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"].as_str() == Some(role))
        .map(message_text)
        .collect()
}

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_turn_round_trips_tool_rounds_over_http() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("note.txt"), "WIRE_NOTE\n").expect("write note");
    std::fs::write(dir.path().join("other.txt"), "OTHER_NOTE\n").expect("write other");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_wire_1", "read", &json!({"path": "note.txt"})),
            Reply::tool_call("call_wire_2", "read", &json!({"path": "other.txt"})),
            Reply::text("both files read"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());

    run_turn(&manager, &session, "read the notes").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3, "two tool rounds then the answer");

    let first = &requests[0];
    assert_eq!(first["model"], json!(MODEL));
    assert_eq!(first["stream"], json!(true));
    assert_eq!(
        first["stream_options"]["include_usage"],
        json!(true),
        "the request asks the endpoint for its usage count"
    );
    assert_eq!(
        first["reasoning_effort"],
        json!("high"),
        "every turn names the effort it runs at"
    );
    assert_eq!(roles(first), vec!["system", "user"]);
    assert_eq!(texts_by_role(first, "user"), vec!["read the notes"]);
    assert!(
        message_text(&first["messages"][0]).contains(dir.path().to_str().expect("utf8")),
        "the system prompt names the workspace"
    );
    assert!(
        tool_names(first).iter().any(|name| name == "read"),
        "the tool list is on the wire: {:?}",
        tool_names(first)
    );

    let second = &requests[1];
    assert_eq!(roles(second), vec!["system", "user", "assistant", "tool"]);
    let call = &second["messages"][2]["tool_calls"][0];
    assert_eq!(call["id"], json!("call_wire_1"));
    assert_eq!(call["type"], json!("function"));
    assert_eq!(call["function"]["name"], json!("read"));
    let arguments: Value = serde_json::from_str(
        call["function"]["arguments"]
            .as_str()
            .expect("arguments text"),
    )
    .expect("json arguments");
    assert_eq!(arguments, json!({"path": "note.txt"}));
    assert_eq!(second["messages"][3]["role"], json!("tool"));
    assert_eq!(second["messages"][3]["tool_call_id"], json!("call_wire_1"));
    assert!(
        message_text(&second["messages"][3]).contains("WIRE_NOTE"),
        "the file the tool read is in the result: {}",
        message_text(&second["messages"][3])
    );

    let third = &requests[2];
    assert_eq!(
        roles(third),
        vec!["system", "user", "assistant", "tool", "assistant", "tool"],
        "each tool call is answered before the next round"
    );
    assert_eq!(
        third["messages"][4]["tool_calls"][0]["id"],
        json!("call_wire_2")
    );
    assert_eq!(third["messages"][5]["tool_call_id"], json!("call_wire_2"));
    assert!(
        message_text(&third["messages"][5]).contains("OTHER_NOTE"),
        "the second result reaches the model"
    );
    assert_eq!(
        texts_by_role(third, "user"),
        vec!["read the notes"],
        "the prompt is carried once, not per round"
    );

    let completed = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0
        .into_iter()
        .rfind(|event| event.kind == sa_proto::session::kinds::LLM_COMPLETED)
        .expect("llm.completed");
    assert_eq!(
        completed.payload["text"],
        json!("both files read"),
        "the streamed answer is assembled from its deltas"
    );
}

#[tokio::test]
async fn a_continued_turn_asks_the_endpoint_to_carry_on_the_answer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![Reply::text("an old pond"), Reply::text("a frog jumps in")],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());

    run_turn(&manager, &session, "write a haiku").await;
    manager
        .start_turn(&NewTurn {
            continue_final: true,
            ..NewTurn::new(&session, ".")
        })
        .expect("continued turn");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "the first turn and its continuation");
    let continued = &requests[1];
    assert_eq!(
        continued["continue_final_message"],
        json!(true),
        "the endpoint is asked to continue the final assistant message"
    );
    assert_eq!(
        roles(continued),
        vec!["system", "user", "assistant"],
        "the transcript ends on the answer being continued"
    );
    assert_eq!(
        texts_by_role(continued, "user"),
        vec!["write a haiku"],
        "the marker prompt is not sent to the model"
    );
}

#[tokio::test]
async fn a_second_turn_ends_the_wire_on_its_own_prompt() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("note.txt"), "WIRE_NOTE\n").expect("write note");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_x", "read", &json!({"path": "note.txt"})),
            Reply::text("looked into x"),
            Reply::text("looked into y"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());

    run_turn(&manager, &session, "Look into X").await;
    run_turn(&manager, &session, "Look into Y").await;

    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        3,
        "one tool round, its answer, then turn two"
    );
    let second_turn = &requests[2];

    assert_eq!(
        roles(second_turn),
        vec!["system", "user", "assistant", "tool", "assistant", "user"],
        "the second turn carries the first turn's round and answer, then its own prompt"
    );
    assert_eq!(
        texts_by_role(second_turn, "user"),
        vec!["Look into X", "Look into Y"],
        "the first prompt appears once and the new prompt ends the conversation"
    );
    assert_eq!(
        message_text(&second_turn["messages"][4]),
        "looked into x",
        "the first turn's answer is in the history"
    );
    assert_eq!(
        message_text(
            second_turn["messages"]
                .as_array()
                .expect("messages")
                .last()
                .expect("last")
        ),
        "Look into Y",
        "the newest prompt is the last message"
    );
}

#[tokio::test]
async fn a_long_session_sends_its_newest_turns_over_the_wire() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    // each turn stores its streamed deltas, its completed answer and its turn events, so
    // four turns of this text put the log well past the one-frame page budget.
    let text = |n: usize| format!("answer-{n} {}", "x".repeat(300_000));
    let mut script: Vec<Reply> = (0..4).map(|n| Reply::text(text(n))).collect();
    script.push(Reply::text("looked into the newest"));
    let mock = MockLlm::start(MODEL, script).await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());

    for n in 0..4 {
        run_turn(&manager, &session, &format!("Look into item {n}")).await;
    }
    run_turn(&manager, &session, "Look into the newest item").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 5, "one request per turn");
    let newest = requests.last().expect("newest request");

    let prompts: Vec<String> = (0..4)
        .map(|n| format!("Look into item {n}"))
        .chain(std::iter::once("Look into the newest item".to_owned()))
        .collect();
    assert_eq!(
        texts_by_role(newest, "user"),
        prompts,
        "the whole conversation is in order and ends on the new prompt"
    );
    assert_eq!(
        roles(newest),
        vec![
            "system",
            "user",
            "assistant",
            "user",
            "assistant",
            "user",
            "assistant",
            "user",
            "assistant",
            "user"
        ]
    );
    let assistant = texts_by_role(newest, "assistant");
    assert!(
        assistant[0].starts_with("answer-0 ") && assistant[3].starts_with("answer-3 "),
        "the newest prior answer is on the wire, not cut off with the middle of the log"
    );
    assert!(
        assistant[3].ends_with('x') && assistant[3].len() > 300_000,
        "the newest answer arrived whole"
    );
    assert_eq!(
        texts_by_role(newest, "user").len(),
        5,
        "no earlier prompt was dropped or repeated"
    );

    let events = manager
        .store()
        .events_tail(&session, 10_000)
        .expect("events");
    assert!(
        events.iter().any(|event| event.kind == kinds::TURN_STARTED
            && event.payload["prompt"] == json!("Look into the newest item")),
        "the newest turn is in the log"
    );
}

#[tokio::test]
async fn compaction_makes_a_unary_call_and_replays_its_summary_over_http() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::text("WIRE_SUMMARY").with_usage(40, 12),
            Reply::text("answered the newest prompt"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), Some(4_000));
    let session = session(&manager, dir.path());

    // a realistic older conversation: each turn carries a large tool result, so the model's
    // view is over the compaction threshold before the new turn begins.
    for n in 0..8 {
        manager
            .append(
                &session,
                kinds::TURN_STARTED,
                &json!({"turn_id": format!("t{n}"), "prompt": format!("step {n}")}),
            )
            .expect("append");
        manager
            .append(
                &session,
                kinds::LLM_COMPLETED,
                &json!({"turn_id": format!("t{n}"), "stop_reason": "tool_calls", "text": ""}),
            )
            .expect("append");
        manager
            .append(
                &session,
                kinds::TOOL_REQUESTED,
                &json!({"call_id": format!("c{n}"), "tool": "shell", "args": {"command": "echo"}}),
            )
            .expect("append");
        manager
            .append(
                &session,
                kinds::TOOL_COMPLETED,
                &json!({"call_id": format!("c{n}"), "output": "y".repeat(3_000)}),
            )
            .expect("append");
    }

    run_turn(&manager, &session, "after the fold").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "one summary call, then the turn itself");
    let summary_call = &requests[0];
    assert_ne!(
        summary_call["stream"],
        json!(true),
        "the summary is asked for as one unary answer"
    );
    assert!(
        summary_call.get("tools").is_none(),
        "the summary call advertises no tools"
    );
    assert_eq!(roles(summary_call), vec!["system", "user"]);
    assert!(
        message_text(&summary_call["messages"][1]).contains("<conversation>"),
        "the summary prompt carries the older conversation"
    );

    let turn_call = &requests[1];
    assert_eq!(turn_call["stream"], json!(true));
    assert_eq!(roles(turn_call)[0], "system");
    assert_eq!(
        roles(turn_call)[1],
        "user",
        "the summary stands in place of the folded turns"
    );
    let users = texts_by_role(turn_call, "user");
    assert!(
        users[0].contains("WIRE_SUMMARY"),
        "the summary is on the wire: {}",
        users[0]
    );
    assert_eq!(
        users.last().map(String::as_str),
        Some("after the fold"),
        "the new prompt closes the conversation"
    );
    assert!(
        !users.iter().any(|text| text == "step 0"),
        "the folded turns are replaced, not repeated beside the summary: {users:?}"
    );

    let applied = manager
        .store()
        .last_event_of_kind(&session, &[kinds::COMPACTION_APPLIED])
        .expect("read")
        .expect("a compaction event");
    assert_eq!(applied.payload["summary"], json!("WIRE_SUMMARY"));
}
