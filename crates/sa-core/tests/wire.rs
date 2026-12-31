//! what the model actually receives over http, against a scripted openai-compatible
//! endpoint: streaming, tool rounds, multiple turns and a long session's history.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "tests assert by panicking"
)]

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockLlm, MockResponse, Reply};
use sa_core::llm::{ModelInfo, OpenAiProvider, Provider};
use sa_core::manager::{Manager, ManagerConfig, NewTurn};
use sa_core::store::Store;
use sa_proto::session::ImageAttachment;
use serde_json::{json, Value};

const MODEL: &str = "wire-model";

fn manager_against(endpoint: &str, dir: &Path, context_limit: Option<u64>) -> Arc<Manager> {
    manager_with(
        endpoint,
        dir,
        vec![ModelInfo::new(MODEL.to_owned(), context_limit, Vec::new())],
        None,
    )
}

fn manager_with(
    endpoint: &str,
    dir: &Path,
    models: Vec<ModelInfo>,
    max_tokens: Option<u64>,
) -> Arc<Manager> {
    let provider = OpenAiProvider::new(endpoint, "test-token").expect("provider");
    let store = Store::open(&dir.join("sa.db")).expect("store");
    Arc::new(Manager::new(
        store,
        Arc::new(
            ManagerConfig::new(
                "test-host".to_owned(),
                Arc::new(provider) as Arc<dyn Provider>,
            )
            .with_lock_dir(dir.join("locks"))
            .with_checkpoint_dir(dir.join("checkpoints"))
            .with_spill_dir(dir.join("spill"))
            .with_projects_dir(
                dir.parent()
                    .and_then(std::path::Path::parent)
                    .map_or_else(|| dir.to_path_buf(), std::path::Path::to_path_buf),
            )
            .with_context_dir(dir.join("context"))
            .with_max_tokens(max_tokens)
            .with_turn_timeout_secs(30)
            .with_tool_timeout_secs(600)
            .with_aux_budget_secs(5)
            .with_models(Arc::new(Mutex::new(models)))
            .with_mcp(Arc::new(sa_core::mcp::Hub::empty()))
            .with_lsp(Arc::new(sa_core::lsp::Hub::new()))
            .with_gate(None),
        ),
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

fn image_urls(message: &Value) -> Vec<String> {
    message["content"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part["image_url"]["url"].as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// a minimal valid png, so the read tool recognises the file as an image.
fn write_png(path: &Path) {
    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4,
        0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15, 0, 1, 5,
        1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    std::fs::write(path, PNG).expect("write png");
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
        json!(75),
        "every turn names the effort it runs at as a numeric score"
    );
    assert_eq!(roles(first), vec!["system", "user"]);
    assert_eq!(texts_by_role(first, "user"), vec!["read the notes"]);
    assert!(
        message_text(&first["messages"][0]).contains(
            dir.path()
                .file_name()
                .and_then(|name| name.to_str())
                .expect("name")
        ),
        "the system prompt names the project, not its full path"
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
        .start_turn(&NewTurn::new(&session, ".").continuing_final())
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
        summary_call["max_tokens"]
            .as_u64()
            .is_some_and(|max| max > 0),
        "a model with a known window gets a summary output cap: {summary_call}"
    );
    let summary_prompt = message_text(&summary_call["messages"][1]);
    assert!(
        summary_prompt.contains("<conversation>"),
        "the summary prompt carries the older conversation"
    );
    assert!(
        summary_prompt.contains("[User]: step")
            && summary_prompt.contains("[Tool result]:")
            && summary_prompt.contains("yyyy"),
        "the summary prompt keeps the prompts and tool results it folds: {summary_prompt}"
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

#[tokio::test]
async fn a_steering_message_stays_once_in_place_across_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("note.txt"), "NOTE\n").expect("note");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call(
                "call_1",
                "shell",
                &json!({"command": "sleep 0.3", "timeout_secs": 5}),
            ),
            Reply::tool_call("call_2", "read", &json!({"path": "note.txt"})),
            Reply::tool_call("call_3", "read", &json!({"path": "note.txt"})),
            Reply::text("final answer"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    manager
        .start_turn(&NewTurn::new(&session, "initial prompt"))
        .expect("start");
    // the first tool call is a shell sleep, so the steer arrives while the turn runs.
    tokio::time::sleep(Duration::from_millis(100)).await;
    manager.steer(&session, "steer once").expect("steer");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 4, "three tool rounds then the answer");
    for (index, request) in requests.iter().enumerate().skip(1) {
        assert_eq!(
            texts_by_role(request, "user"),
            vec!["initial prompt", "steer once"],
            "request {index} carries the prompt and the steer once each"
        );
    }
    let after = &requests[2];
    assert_eq!(
        roles(after),
        vec![
            "system",
            "user",
            "assistant",
            "tool",
            "user",
            "assistant",
            "tool"
        ],
        "the steer sits where it was delivered, not repeated at the end"
    );
    assert_eq!(message_text(&after["messages"][4]), "steer once");
    assert_eq!(
        roles(&requests[3])[4],
        "user",
        "the same position on the round after that"
    );
    assert_eq!(message_text(&requests[3]["messages"][4]), "steer once");
    assert_eq!(
        roles(&requests[3]).last().map(String::as_str),
        Some("tool"),
        "the newest tool result ends the conversation, not a repeated steer"
    );
}

#[tokio::test]
async fn the_advertised_tools_carry_valid_schemas_and_auth_headers_go_out() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(MODEL, vec![Reply::text("ok")]).await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "hello").await;

    let recorded = mock.recorded();
    assert_eq!(recorded.len(), 1, "one chat request");
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].path, "/v1/chat/completions");
    assert_eq!(
        recorded[0].header("authorization"),
        Some("Bearer test-token"),
        "the chat request carries the bearer token"
    );
    assert!(
        recorded[0]
            .header("content-type")
            .is_some_and(|value| value.starts_with("application/json")),
        "the chat request is json: {:?}",
        recorded[0].header("content-type")
    );

    let body = recorded[0].body.as_ref().expect("body");
    let tools = body["tools"].as_array().expect("tools");
    let names = tool_names(body);
    for expected in [
        "delete",
        "edit",
        "goal_done",
        "list",
        "lsp",
        "read",
        "search",
        "shell",
        "todo",
        "web_fetch",
        "web_search",
        "write",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "the {expected} tool is advertised: {names:?}"
        );
    }
    assert!(
        !names.iter().any(|name| name == "bash"),
        "the shell tool is named shell, not bash: {names:?}"
    );
    for tool in tools {
        let function = &tool["function"];
        let name = function["name"].as_str().unwrap_or_default();
        assert!(
            !function["description"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .is_empty(),
            "{name} has a description"
        );
        let parameters = &function["parameters"];
        assert_eq!(
            parameters["type"],
            json!("object"),
            "{name} takes an object"
        );
        let properties = parameters["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{name} has a properties map"));
        for required in parameters["required"].as_array().into_iter().flatten() {
            let key = required.as_str().unwrap_or_default();
            assert!(
                properties.contains_key(key),
                "{name} requires {key}, which it does not declare"
            );
        }
    }
}

#[tokio::test]
async fn parallel_tool_calls_survive_into_the_next_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("a.txt"), "AAA\n").expect("write a");
    std::fs::write(dir.path().join("b.txt"), "BBB\n").expect("write b");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::default()
                .with_tool_call("call_a", "read", &json!({"path": "a.txt"}))
                .with_tool_call("call_b", "read", &json!({"path": "b.txt"})),
            Reply::text("read both"),
            Reply::text("second turn answer"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "turn one").await;
    run_turn(&manager, &session, "turn two").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate().skip(1) {
        let calls = request["messages"][2]["tool_calls"]
            .as_array()
            .unwrap_or_else(|| panic!("request {index} carries the assistant calls"));
        let ids: Vec<&str> = calls
            .iter()
            .filter_map(|call| call["id"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["call_a", "call_b"],
            "request {index} keeps every call in the assistant message"
        );
        assert_eq!(
            roles(request),
            if index == 1 {
                vec!["system", "user", "assistant", "tool", "tool"]
            } else {
                vec![
                    "system",
                    "user",
                    "assistant",
                    "tool",
                    "tool",
                    "assistant",
                    "user",
                ]
            }
        );
    }
    let second = &requests[1];
    assert_eq!(second["messages"][3]["tool_call_id"], json!("call_a"));
    assert!(message_text(&second["messages"][3]).contains("AAA"));
    assert_eq!(second["messages"][4]["tool_call_id"], json!("call_b"));
    assert!(message_text(&second["messages"][4]).contains("BBB"));

    let next_turn = &requests[2];
    assert_eq!(next_turn["messages"][3]["tool_call_id"], json!("call_a"));
    assert_eq!(next_turn["messages"][4]["tool_call_id"], json!("call_b"));
    assert!(
        message_text(&next_turn["messages"][3]).contains("AAA")
            && message_text(&next_turn["messages"][4]).contains("BBB"),
        "both results are still paired in the next turn's transcript"
    );
}

#[tokio::test]
async fn fragmented_tool_call_arguments_assemble_on_the_wire() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("note.txt"), "FRAGMENT_NOTE\n").expect("write note");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_frag", "read", &json!({"path": "note.txt"}))
                .with_fragmented_tool_calls(),
            Reply::text("read it"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "read note").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let call = &requests[1]["messages"][2]["tool_calls"][0];
    assert_eq!(call["id"], json!("call_frag"));
    let arguments: Value =
        serde_json::from_str(call["function"]["arguments"].as_str().expect("arguments"))
            .expect("json arguments");
    assert_eq!(
        arguments,
        json!({"path": "note.txt"}),
        "arguments split across sse deltas are joined before the next call"
    );
    assert_eq!(
        requests[1]["messages"][3]["tool_call_id"],
        json!("call_frag")
    );
    assert!(message_text(&requests[1]["messages"][3]).contains("FRAGMENT_NOTE"));
}

#[tokio::test]
async fn reasoning_deltas_are_recorded_and_never_become_the_answer() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let reasoning = "think ".repeat(20);
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::text("clean answer")
                .with_reasoning(reasoning.clone())
                .with_usage(42, 7)
                .with_cached_tokens(5),
            Reply::text("next answer"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "ask something").await;
    run_turn(&manager, &session, "ask again").await;

    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    let thought: String = events
        .iter()
        .filter(|event| event.kind == kinds::LLM_REASONING)
        .filter_map(|event| event.payload["text"].as_str())
        .collect();
    assert_eq!(
        thought, reasoning,
        "every reasoning delta is recorded in order"
    );
    let completed = events
        .iter()
        .rfind(|event| event.kind == kinds::LLM_COMPLETED)
        .expect("llm.completed");
    assert_eq!(completed.payload["text"], json!("next answer"));
    let first_answer = events
        .iter()
        .find(|event| event.kind == kinds::LLM_COMPLETED)
        .expect("first answer");
    assert_eq!(
        first_answer.payload["text"],
        json!("clean answer"),
        "reasoning is not part of the answer text"
    );
    assert_eq!(first_answer.payload["usage"]["prompt_tokens"], json!(42));
    assert_eq!(first_answer.payload["usage"]["completion_tokens"], json!(7));
    assert_eq!(first_answer.payload["usage"]["cached_tokens"], json!(5));
    let turn_completed = events
        .iter()
        .find(|event| {
            event.kind == kinds::TURN_COMPLETED && event.payload["usage"]["prompt_tokens"] == 42
        })
        .expect("turn completed with usage");
    assert_eq!(turn_completed.payload["context"]["tokens"], json!(42));
    assert_eq!(turn_completed.payload["usage"]["cached_tokens"], json!(5));

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let history = &requests[1]["messages"];
    assert_eq!(history[2]["role"], json!("assistant"));
    assert_eq!(
        history[2]["content"],
        json!("clean answer"),
        "the next turn replays the answer, not its reasoning"
    );
    assert!(
        !serde_json::to_string(history)
            .expect("json")
            .contains("think think"),
        "reasoning does not leak into the next turn's transcript"
    );
}

#[tokio::test]
async fn an_unknown_tool_call_is_answered_and_survives_the_replay() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_unknown", "nope", &json!({})),
            Reply::text("recovered"),
            Reply::text("next turn"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "call nope").await;
    run_turn(&manager, &session, "next").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        let call = &request["messages"][2]["tool_calls"][0];
        assert_eq!(call["function"]["name"], json!("nope"));
        assert_eq!(call["id"], json!("call_unknown"));
        let result = &request["messages"][3];
        assert_eq!(result["role"], json!("tool"));
        assert_eq!(result["tool_call_id"], json!("call_unknown"));
        assert!(
            message_text(result).contains("unknown tool") && message_text(result).contains("nope"),
            "the refusal names the tool and lists what exists: {}",
            message_text(result)
        );
    }
}

#[tokio::test]
async fn a_failed_tool_is_reported_to_the_model_as_a_tool_result() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_missing", "read", &json!({"path": "missing.txt"})),
            Reply::text("could not read it"),
            Reply::text("next turn"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "read missing.txt").await;
    run_turn(&manager, &session, "next").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        let result = &request["messages"][3];
        assert_eq!(result["role"], json!("tool"));
        assert_eq!(result["tool_call_id"], json!("call_missing"));
        assert!(
            message_text(result).starts_with("error:"),
            "a failed tool is an error result, not dropped: {}",
            message_text(result)
        );
        assert!(message_text(result).contains("missing.txt"));
    }
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    assert!(
        events.iter().any(|event| event.kind == kinds::TOOL_FAILED
            && event.payload["call_id"] == json!("call_missing")),
        "the log records the failure"
    );
}

#[tokio::test]
async fn a_flooding_tool_result_is_capped_and_spilled_on_the_wire() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call(
                "call_flood",
                "shell",
                &json!({"command": "seq 1 30000", "timeout_secs": 10}),
            ),
            Reply::text("done"),
            Reply::text("next"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "print a lot").await;
    run_turn(&manager, &session, "next").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        let result = &request["messages"][3];
        let text = message_text(result);
        assert!(
            text.contains("earlier lines dropped") && text.contains("full output at"),
            "the capped result names the spill and the cut: {text:?}"
        );
        assert!(
            text.len() < 100_000,
            "the capped result is bounded: {} bytes",
            text.len()
        );
        assert!(
            text.contains("30000"),
            "the tail of the output is what is kept: {:?}",
            text.get(text.len().saturating_sub(80)..)
                .unwrap_or_default()
        );
    }
    let spill = std::fs::read_dir(dir.path().join("spill")).expect("spill dir");
    assert!(
        spill.count() > 0,
        "the whole output is stored where the model can read it"
    );
}

#[tokio::test]
async fn a_tool_image_reaches_the_model_and_stays_in_later_turns() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    write_png(&dir.path().join("shot.png"));
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_img", "read", &json!({"path": "shot.png"})),
            Reply::text("saw the picture"),
            Reply::text("next turn"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "look at shot.png").await;
    run_turn(&manager, &session, "next").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for request in &requests[1..] {
        let serialized = serde_json::to_string(&request["messages"]).expect("json");
        assert!(
            serialized.contains("data:image/png;base64,"),
            "the tool's picture rides back on the wire: {serialized}"
        );
        let result = &request["messages"][3];
        assert_eq!(result["role"], json!("tool"));
        assert_eq!(result["tool_call_id"], json!("call_img"));
    }
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    let completed = events
        .iter()
        .find(|event| event.kind == kinds::TOOL_COMPLETED)
        .expect("tool.completed");
    assert_eq!(
        completed.payload["images"][0]["media_type"],
        json!("image/png")
    );
}

#[tokio::test]
async fn a_user_image_is_carried_into_later_turns() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![Reply::text("saw it"), Reply::text("still seen")],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    let images = vec![ImageAttachment::new(
        "image/png",
        "QUJD",
        Some("shot.png".to_owned()),
    )];
    manager
        .start_turn(&NewTurn::new(&session, "look at this").with_images(&images))
        .expect("start");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    run_turn(&manager, &session, "follow up").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        image_urls(&requests[0]["messages"][1]),
        vec!["data:image/png;base64,QUJD"],
        "the attached picture is on the first prompt"
    );
    assert_eq!(
        image_urls(&requests[1]["messages"][1]),
        vec!["data:image/png;base64,QUJD"],
        "the earlier prompt keeps its picture in the next turn's history"
    );
    assert_eq!(
        message_text(&requests[1]["messages"][1]),
        "look at this",
        "and its text is still beside it"
    );
}

#[tokio::test]
async fn a_repeated_prompt_in_a_later_turn_is_sent_twice() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(MODEL, vec![Reply::text("one"), Reply::text("two")]).await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "same prompt").await;
    run_turn(&manager, &session, "same prompt").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        texts_by_role(&requests[1], "user"),
        vec!["same prompt", "same prompt"],
        "two separate turns asking the same thing are both history"
    );
}

#[tokio::test]
async fn an_early_steer_becomes_the_next_message_not_before_the_prompt() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![Reply::text("first answer"), Reply::text("steered answer")],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    manager
        .start_turn(&NewTurn::new(&session, "original prompt"))
        .expect("start");
    manager
        .steer(&session, "immediate steer")
        .expect("queue steer before the first model call");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        2,
        "an opening steer is its own following turn"
    );
    assert_eq!(
        texts_by_role(&requests[0], "user"),
        vec!["original prompt"],
        "the steer never comes before the prompt it followed"
    );
    assert_eq!(
        roles(&requests[1]),
        vec!["system", "user", "assistant", "user"],
        "the steer lands after the opening answer"
    );
    assert_eq!(
        texts_by_role(&requests[1], "user"),
        vec!["original prompt", "immediate steer"]
    );
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    assert!(
        !events.iter().any(|event| event.kind == kinds::TURN_STEERED),
        "the early steer is a turn prompt, not an in-turn steer"
    );
}

#[tokio::test]
async fn a_follow_up_becomes_the_next_turn_and_appears_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call(
                "call_sleep",
                "shell",
                &json!({"command": "sleep 0.2", "timeout_secs": 5}),
            ),
            Reply::text("turn one answer"),
            Reply::text("turn two answer"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    manager
        .start_turn(&NewTurn::new(&session, "turn one"))
        .expect("start");
    manager
        .follow_up(&session, "later follow up")
        .expect("queue follow up");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 3, "two rounds then the follow-up turn");
    let follow_up = &requests[2];
    assert_eq!(
        roles(follow_up),
        vec!["system", "user", "assistant", "tool", "assistant", "user"]
    );
    assert_eq!(
        texts_by_role(follow_up, "user"),
        vec!["turn one", "later follow up"],
        "the follow-up becomes the next prompt, once"
    );
    assert!(
        texts_by_role(follow_up, "assistant")
            .iter()
            .any(|text| text == "turn one answer"),
        "the previous turn's answer is in its history"
    );
}

#[tokio::test]
async fn goal_nudges_reach_the_wire_and_stop_at_the_budget() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![Reply::text("first answer"), Reply::text("after the nudge")],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    manager
        .set_goal(&session, "ship the widget", 1)
        .expect("set goal");
    run_turn(&manager, &session, "start working").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "the goal loop nudged once");
    let nudged = &requests[1];
    let users = texts_by_role(nudged, "user");
    assert_eq!(users[0], "start working");
    assert!(
        users[1].contains("Keep working on the goal: ship the widget"),
        "the daemon's nudge prompt is on the wire: {}",
        users[1]
    );
    assert_eq!(users.len(), 2, "the goal prompt is sent once");
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    assert!(
        events
            .iter()
            .any(|event| event.kind == kinds::GOAL_NUDGED
                && event.payload["iteration"] == json!(1)),
        "the nudge is recorded"
    );
    assert!(
        events.iter().any(|event| event.kind == kinds::GOAL_STOPPED
            && event.payload["reason"] == json!("exhausted")),
        "the loop stops at its budget"
    );
}

#[tokio::test]
async fn per_session_model_effort_and_output_cap_reach_the_wire() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![Reply::text("one"), Reply::text("two"), Reply::text("three")],
    )
    .await;
    let manager = manager_with(
        mock.endpoint(),
        dir.path(),
        vec![
            ModelInfo::new(
                "alpha".to_owned(),
                None,
                vec!["low".to_owned(), "high".to_owned()],
            )
            .with_default_effort("low".to_owned()),
            ModelInfo::new("beta".to_owned(), None, vec!["high".to_owned()])
                .with_default_effort("high".to_owned()),
        ],
        Some(512),
    );
    let session = session(&manager, dir.path());

    run_turn(&manager, &session, "first").await;
    manager.set_model(&session, "beta").expect("set model");
    manager.set_effort(&session, "medium").expect("set effort");
    run_turn(&manager, &session, "second").await;
    manager.set_model(&session, "alpha").expect("set model");
    run_turn(&manager, &session, "third").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["model"], json!("alpha"));
    assert_eq!(
        requests[0]["reasoning_effort"],
        json!(50),
        "the model's own default effort is sent as its numeric score"
    );
    assert_eq!(
        requests[0]["max_tokens"],
        json!(512),
        "the configured output cap is sent"
    );
    assert_eq!(requests[1]["model"], json!("beta"));
    assert_eq!(
        requests[1]["reasoning_effort"],
        json!(75),
        "an effort the selected model does not list becomes the nearest one it does"
    );
    assert_eq!(requests[2]["model"], json!("alpha"));
    assert_eq!(
        requests[2]["reasoning_effort"],
        json!(50),
        "a tie between levels prefers the lower one"
    );
}

#[tokio::test]
async fn finish_reason_and_usage_reach_the_events_and_the_session_totals() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::text("cut")
                .with_finish_reason("length")
                .with_usage(123, 45)
                .with_cached_tokens(7),
            Reply::text("filtered")
                .with_finish_reason("content_filter")
                .with_usage(50, 0),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "first").await;
    run_turn(&manager, &session, "second").await;

    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    let completed: Vec<&Value> = events
        .iter()
        .filter(|event| event.kind == kinds::TURN_COMPLETED)
        .map(|event| &event.payload)
        .collect();
    assert_eq!(completed.len(), 1, "the clean cut completes the turn");
    assert_eq!(completed[0]["finish_reason"], json!("length"));
    assert_eq!(completed[0]["usage"]["prompt_tokens"], json!(123));
    assert_eq!(completed[0]["usage"]["completion_tokens"], json!(45));
    assert_eq!(completed[0]["usage"]["cached_tokens"], json!(7));
    assert_eq!(completed[0]["context"]["tokens"], json!(123));
    let llm: Vec<&Value> = events
        .iter()
        .filter(|event| event.kind == kinds::LLM_COMPLETED)
        .map(|event| &event.payload)
        .collect();
    assert_eq!(llm[0]["stop_reason"], json!("length"));
    assert_eq!(
        llm[1]["stop_reason"],
        json!("content_filter"),
        "the filtered answer is still recorded"
    );
    let interrupted = events
        .iter()
        .find(|event| event.kind == kinds::TURN_INTERRUPTED)
        .expect("a content-filtered turn does not complete cleanly");
    let cause = interrupted.payload["cause"].as_str().unwrap_or_default();
    assert!(
        cause.to_lowercase().contains("filter"),
        "the cause names the filter: {cause}"
    );
    let usage = manager.usage(&session).expect("usage");
    assert_eq!(usage.prompt_tokens, 173);
    assert_eq!(usage.completion_tokens, 45);
    assert_eq!(usage.cached_tokens, 7);
}

#[tokio::test]
async fn a_continued_turn_stops_asking_to_continue_after_a_tool_call_on_the_wire() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("note.txt"), "CONTINUE_NOTE\n").expect("write note");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_cont", "read", &json!({"path": "note.txt"})),
            Reply::text("a frog jumps in"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    manager
        .append(
            &session,
            kinds::TURN_STARTED,
            &json!({"turn_id": "t1", "prompt": "write a haiku"}),
        )
        .expect("append");
    manager
        .append(
            &session,
            kinds::LLM_COMPLETED,
            &json!({
                "turn_id": "t1",
                "stop_reason": "cancelled",
                "text": "an old",
                "purpose": "turn"
            }),
        )
        .expect("append");
    manager
        .start_turn(&NewTurn::new(&session, ".").continuing_final())
        .expect("continued turn");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let first = &requests[0];
    assert_eq!(first["continue_final_message"], json!(true));
    assert_eq!(roles(first), vec!["system", "user", "assistant"]);
    assert_eq!(
        message_text(
            first["messages"]
                .as_array()
                .expect("messages")
                .last()
                .expect("last")
        ),
        "an old",
        "the transcript ends on the answer being continued"
    );
    assert!(
        !texts_by_role(first, "user").iter().any(|text| text == "."),
        "the marker prompt is never sent"
    );
    let second = &requests[1];
    assert_ne!(
        second
            .get("continue_final_message")
            .and_then(Value::as_bool),
        Some(true),
        "after a tool call the transcript ends on the result, so it must not ask to continue"
    );
    let tool_result = second["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| message["role"] == json!("tool"))
        .expect("the continued run carries the tool result");
    assert!(
        message_text(tool_result).contains("CONTINUE_NOTE"),
        "the tool result reaches the continued run: {tool_result:?}"
    );
}

/// appends one older turn with a large tool result so compaction has something to fold.
fn append_old_turn(manager: &Arc<Manager>, session: &str, n: usize, bytes: usize) {
    use sa_proto::session::kinds;
    manager
        .append(
            session,
            kinds::TURN_STARTED,
            &json!({"turn_id": format!("old{n}"), "prompt": format!("step {n}")}),
        )
        .expect("append");
    manager
        .append(
            session,
            kinds::LLM_COMPLETED,
            &json!({"turn_id": format!("old{n}"), "stop_reason": "tool_calls", "text": ""}),
        )
        .expect("append");
    manager
        .append(
            session,
            kinds::TOOL_REQUESTED,
            &json!({"call_id": format!("c{n}"), "tool": "shell", "args": {"command": "echo"}}),
        )
        .expect("append");
    manager
        .append(
            session,
            kinds::TOOL_COMPLETED,
            &json!({"call_id": format!("c{n}"), "output": "y".repeat(bytes)}),
        )
        .expect("append");
}

#[tokio::test]
async fn a_second_compaction_carries_the_previous_summary_on_the_wire() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::text("FIRST_SUMMARY").with_usage(40, 12),
            Reply::text("FIRST_PREFIX").with_usage(20, 8),
            Reply::text("SECOND_SUMMARY").with_usage(40, 12),
            Reply::text("SECOND_PREFIX").with_usage(20, 8),
        ],
    )
    .await;
    let manager = manager_with(
        mock.endpoint(),
        dir.path(),
        vec![ModelInfo::new(MODEL.to_owned(), Some(4_000), Vec::new())],
        None,
    );
    let session = session(&manager, dir.path());
    for n in 0..9 {
        append_old_turn(&manager, &session, n, 8_000);
    }
    assert!(
        manager
            .maybe_compact(&session, MODEL)
            .await
            .expect("compaction")
            .is_some(),
        "the first compaction folded the older turns"
    );
    for n in 9..11 {
        append_old_turn(&manager, &session, n, 8_000);
    }
    assert!(
        manager
            .maybe_compact(&session, MODEL)
            .await
            .expect("compaction")
            .is_some(),
        "the second compaction folded the new turns"
    );

    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        4,
        "two compactions, each with a history summary and a split-turn prefix"
    );
    let first_prompt = texts_by_role(&requests[0], "user");
    assert!(
        first_prompt[0].contains("<conversation>")
            && !first_prompt[0].contains("<previous-summary>"),
        "the first summary carries only the conversation"
    );
    let second_prompt = requests
        .iter()
        .skip(1)
        .map(|request| texts_by_role(request, "user"))
        .find(|prompts| {
            prompts
                .first()
                .is_some_and(|prompt| prompt.contains("<previous-summary>"))
        })
        .expect("a later summary updates the first");
    assert!(
        second_prompt[0].contains("<previous-summary>")
            && second_prompt[0].contains("FIRST_SUMMARY"),
        "the second summary asks for an update on the first: {}",
        second_prompt[0]
    );
    for request in &requests {
        assert_ne!(request["stream"], json!(true), "summaries are unary");
        assert!(
            request.get("tools").is_none(),
            "summaries advertise no tools"
        );
    }
}

#[tokio::test]
async fn a_truncated_summary_is_discarded_and_the_full_history_is_sent() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::text("partial summary").with_finish_reason("length"),
            Reply::text("actual answer"),
        ],
    )
    .await;
    let manager = manager_with(
        mock.endpoint(),
        dir.path(),
        vec![ModelInfo::new(MODEL.to_owned(), Some(4_000), Vec::new())],
        None,
    );
    let session = session(&manager, dir.path());
    for n in 0..8 {
        append_old_turn(&manager, &session, n, 3_000);
    }
    run_turn(&manager, &session, "after the fold").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "one refused summary then the turn");
    assert_ne!(requests[0]["stream"], json!(true));
    assert_eq!(requests[1]["stream"], json!(true));
    let users = texts_by_role(&requests[1], "user");
    assert_eq!(
        users.first().map(String::as_str),
        Some("step 0"),
        "nothing was folded, so the oldest turn is still the first message: {users:?}"
    );
    assert_eq!(users.last().map(String::as_str), Some("after the fold"));
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    assert!(
        !events
            .iter()
            .any(|event| event.kind == kinds::COMPACTION_APPLIED),
        "a cut-short summary is not applied"
    );
}

#[tokio::test]
async fn no_compaction_call_is_made_when_the_model_window_is_unknown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(MODEL, vec![Reply::text("answer")]).await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    for n in 0..8 {
        append_old_turn(&manager, &session, n, 300_000);
    }
    run_turn(&manager, &session, "new prompt").await;
    let requests = mock.requests();
    assert_eq!(
        requests.len(),
        1,
        "unknown window means no summary call, only the turn"
    );
    assert_eq!(requests[0]["stream"], json!(true));
}

#[tokio::test]
async fn an_http_error_interrupts_the_turn_and_the_next_turn_works() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start_with(
        MODEL,
        vec![
            MockResponse::Http {
                status: 400,
                body: json!({"error": {"message": "bad request"}}).to_string(),
            },
            MockResponse::Reply(Reply::text("recovered")),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    manager
        .start_turn(&NewTurn::new(&session, "first"))
        .expect("start");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    let interrupted = events
        .iter()
        .find(|event| event.kind == kinds::TURN_INTERRUPTED)
        .expect("the failed turn is interrupted");
    let cause = interrupted.payload["cause"].as_str().unwrap_or_default();
    assert!(
        cause.contains("400") || cause.contains("bad request"),
        "the cause names the endpoint failure: {cause}"
    );

    run_turn(&manager, &session, "second").await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "the retry is a new turn, not a loop");
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    assert!(
        events
            .iter()
            .any(|event| event.kind == kinds::TURN_COMPLETED
                && event.payload["finish_reason"] == json!("stop")),
        "the next turn completes"
    );
}

#[tokio::test]
async fn a_truncated_stream_keeps_its_partial_answer_for_the_next_turn() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let partial = format!(
        "data: {}\n\n",
        json!({
            "id": "chatcmpl-wire",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": MODEL,
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "partial answer"},
                "finish_reason": null
            }]
        })
    );
    let mock = MockLlm::start_with(
        MODEL,
        vec![
            MockResponse::RawSse(partial),
            MockResponse::Reply(Reply::text("next answer")),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    manager
        .start_turn(&NewTurn::new(&session, "first"))
        .expect("start");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    assert!(
        events.iter().any(|event| event.kind == kinds::LLM_COMPLETED
            && event.payload["stop_reason"] == json!("cancelled")
            && event.payload["text"] == json!("partial answer")),
        "the partial answer is recorded for the next turn"
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == kinds::TURN_INTERRUPTED),
        "the turn is interrupted"
    );

    run_turn(&manager, &session, "second").await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert_eq!(
        roles(second),
        vec!["system", "user", "assistant", "user"],
        "the next turn carries the partial answer once"
    );
    assert_eq!(
        message_text(&second["messages"][2]),
        "partial answer",
        "the partial answer is history, not lost"
    );
    assert_eq!(texts_by_role(second, "user"), vec!["first", "second"]);
}

#[tokio::test]
async fn malformed_and_empty_streams_interrupt_the_turn_and_the_next_turn_works() {
    use sa_proto::session::kinds;

    for (name, raw) in [
        ("malformed", "data: {not json\n\n"),
        ("empty", "data: [DONE]\n\n"),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mock = MockLlm::start_with(
            MODEL,
            vec![
                MockResponse::RawSse(raw.to_owned()),
                MockResponse::Reply(Reply::text(format!("recovered from {name}"))),
            ],
        )
        .await;
        let manager = manager_against(mock.endpoint(), dir.path(), None);
        let session = session(&manager, dir.path());
        manager
            .start_turn(&NewTurn::new(&session, "first"))
            .expect("start");
        for _ in 0..500 {
            if manager.turn_status(&session).state == "idle" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let events = manager
            .store()
            .events_since(&session, 0, 10_000)
            .expect("events")
            .0;
        assert!(
            events
                .iter()
                .any(|event| event.kind == kinds::TURN_INTERRUPTED),
            "{name}: the turn is interrupted"
        );
        run_turn(&manager, &session, "second").await;
        let requests = mock.requests();
        assert_eq!(
            requests.len(),
            2,
            "{name}: the next turn makes one more request"
        );
        let events = manager
            .store()
            .events_since(&session, 0, 10_000)
            .expect("events")
            .0;
        assert!(
            events
                .iter()
                .any(|event| event.kind == kinds::TURN_COMPLETED),
            "{name}: the next turn completes"
        );
    }
}

#[tokio::test]
async fn a_cancelled_tool_round_is_closed_and_carried_as_an_error_result() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call(
                "call_sleep",
                "shell",
                &json!({"command": "sleep 2", "timeout_secs": 5}),
            ),
            Reply::text("next answer"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    manager
        .start_turn(&NewTurn::new(&session, "first"))
        .expect("start");
    for _ in 0..500 {
        let events = manager
            .store()
            .events_since(&session, 0, 10_000)
            .expect("events")
            .0;
        if events
            .iter()
            .any(|event| event.kind == kinds::TOOL_REQUESTED)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    manager.cancel_turn(&session).expect("cancel");
    for _ in 0..500 {
        if manager.turn_status(&session).state == "idle" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    assert!(
        events.iter().any(|event| event.kind == kinds::TOOL_FAILED
            && event.payload["call_id"] == json!("call_sleep")
            && event.payload["class"] == json!("interrupted")),
        "the open tool call is closed"
    );
    assert!(
        events
            .iter()
            .any(|event| event.kind == kinds::TURN_INTERRUPTED),
        "the turn is interrupted"
    );

    run_turn(&manager, &session, "second").await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert_eq!(
        roles(second),
        vec!["system", "user", "assistant", "tool", "user"]
    );
    assert_eq!(
        second["messages"][2]["tool_calls"][0]["id"],
        json!("call_sleep")
    );
    assert_eq!(second["messages"][3]["tool_call_id"], json!("call_sleep"));
    assert!(
        message_text(&second["messages"][3]).contains("cancelled before the tool finished"),
        "the next model sees the cancelled call answered: {}",
        message_text(&second["messages"][3])
    );
    assert_eq!(texts_by_role(second, "user"), vec!["first", "second"]);
}

#[tokio::test]
async fn malformed_tool_arguments_are_corrected_on_the_wire() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::default().with_raw_tool_call("call_bad", "read", "{not json"),
            Reply::text("recovered"),
            Reply::text("next turn"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "first").await;
    run_turn(&manager, &session, "next").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    let corrected = &requests[1];
    assert_eq!(
        roles(corrected),
        vec!["system", "user", "assistant", "tool"]
    );
    let call = &corrected["messages"][2]["tool_calls"][0];
    assert_eq!(call["id"], json!("call_bad"));
    assert_eq!(
        serde_json::from_str::<Value>(call["function"]["arguments"].as_str().expect("arguments"))
            .expect("json"),
        json!({}),
        "malformed arguments go back as an empty object, not the broken text"
    );
    let refusal = message_text(&corrected["messages"][3]);
    assert!(
        refusal.contains("not a JSON object") && refusal.contains("read"),
        "the model is told to call the tool again with an object: {refusal}"
    );
    let next_turn = &requests[2];
    assert_eq!(
        roles(next_turn),
        vec!["system", "user", "assistant", "user"],
        "the recovered answer is history and the unrecorded malformed round is not invented"
    );
    assert_eq!(message_text(&next_turn["messages"][2]), "recovered");
}

#[tokio::test]
async fn schema_invalid_tool_arguments_are_refused_and_reported_to_the_model() {
    use sa_proto::session::kinds;

    let dir = tempfile::tempdir().expect("tempdir");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_missing_path", "read", &json!({})),
            Reply::text("fixed"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "read something").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 2);
    let result = &requests[1]["messages"][3];
    assert_eq!(result["role"], json!("tool"));
    assert_eq!(result["tool_call_id"], json!("call_missing_path"));
    let text = message_text(result);
    assert!(
        text.starts_with("error:") && text.contains("path"),
        "the tool's schema refusal names what is missing: {text}"
    );
    let events = manager
        .store()
        .events_since(&session, 0, 10_000)
        .expect("events")
        .0;
    assert!(
        events.iter().any(|event| event.kind == kinds::TOOL_FAILED
            && event.payload["call_id"] == json!("call_missing_path")
            && event.payload["class"] == json!("tool_error")),
        "the log records the refusal as a tool failure"
    );
}

#[tokio::test]
async fn text_before_a_tool_call_is_kept_beside_the_calls_in_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("note.txt"), "BESIDE_NOTE\n").expect("write note");
    let mock = MockLlm::start(
        MODEL,
        vec![
            Reply::tool_call("call_beside", "read", &json!({"path": "note.txt"}))
                .with_text("I will read the note."),
            Reply::text("read it"),
            Reply::text("next"),
        ],
    )
    .await;
    let manager = manager_against(mock.endpoint(), dir.path(), None);
    let session = session(&manager, dir.path());
    run_turn(&manager, &session, "first").await;
    run_turn(&manager, &session, "second").await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate().skip(1) {
        let assistant = &request["messages"][2];
        assert_eq!(
            assistant["content"],
            json!("I will read the note."),
            "request {index} keeps the assistant text before its call"
        );
        assert_eq!(assistant["tool_calls"][0]["id"], json!("call_beside"));
    }
}
