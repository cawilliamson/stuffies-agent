//! the daemon end to end against a real http llm endpoint: startup catalog discovery,
//! effort probing and turns over the socket.
#![expect(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "tests assert by panicking"
)]

mod common;
#[path = "../../sa-core/tests/common/mod.rs"]
mod llm_mock;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{call, create, Daemon, Wire};
use llm_mock::{MockLlm, MockResponse, Reply};
use sa_core::llm::{OpenAiProvider, Provider};
use serde_json::{json, Value};

async fn wait_completed_turns(wire: &mut Wire, session: &str, count: usize) -> Vec<Value> {
    for _ in 0..500 {
        let replay = call(
            wire,
            9,
            "events.replay",
            json!({"session_id": session, "from_seq": 0, "limit": 5000}),
        )
        .await;
        let events = replay["result"]["events"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let completed: Vec<Value> = events
            .into_iter()
            .filter(|event| event["kind"] == json!("turn.completed"))
            .collect();
        if completed.len() >= count {
            return completed;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("only saw fewer than {count} completed turns");
}

#[tokio::test]
async fn the_daemon_discovers_a_model_probes_it_and_runs_turns_over_http() {
    let turns = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&turns);
    let mock = MockLlm::start_dynamic("wire-model", move |_request, body| {
        if body.get("tools").is_none() {
            return MockResponse::Http {
                status: 400,
                body: r#"{"error":"probe refused"}"#.to_owned(),
            };
        }
        match counter.fetch_add(1, Ordering::SeqCst) {
            0 => Reply::tool_call("call_daemon", "read", &json!({"path": "note.txt"})).into(),
            1 => Reply::text("daemon read the note")
                .with_usage(31, 4)
                .with_cached_tokens(1)
                .into(),
            _ => Reply::text("daemon second answer").with_usage(20, 3).into(),
        }
    })
    .await;
    let provider: Arc<dyn Provider> =
        Arc::new(OpenAiProvider::new(mock.endpoint(), "sk-daemon").expect("provider"));
    let daemon = Daemon::with_provider(provider, |cfg| {
        cfg.model = String::new();
    })
    .await;
    let root = daemon.root().to_path_buf();
    std::fs::write(root.join("note.txt"), "DAEMON_NOTE\n").expect("write note");

    let mut wire = daemon.client().await;
    let session = create(&mut wire, &root.to_string_lossy()).await;
    let first = call(
        &mut wire,
        2,
        "turn.start",
        json!({"session_id": session, "prompt": "read note.txt", "detach": false}),
    )
    .await;
    assert!(first["result"]["turn_id"].is_string(), "{first}");
    let completed = wait_completed_turns(&mut wire, &session, 1).await;
    assert_eq!(completed[0]["payload"]["finish_reason"], json!("stop"));
    assert_eq!(
        completed[0]["payload"]["usage"]["prompt_tokens"],
        json!(41),
        "the turn's usage sums both model calls"
    );
    assert_eq!(
        completed[0]["payload"]["usage"]["completion_tokens"],
        json!(6)
    );
    assert_eq!(completed[0]["payload"]["usage"]["cached_tokens"], json!(1));

    let second = call(
        &mut wire,
        3,
        "turn.start",
        json!({"session_id": session, "prompt": "Look into Y", "detach": false}),
    )
    .await;
    assert!(second["result"]["turn_id"].is_string(), "{second}");
    wait_completed_turns(&mut wire, &session, 2).await;

    // the prober runs in the background; wait for all its attempts to land.
    for _ in 0..200 {
        let probes = mock
            .recorded()
            .into_iter()
            .filter(|request| {
                request.method == "POST"
                    && request
                        .body
                        .as_ref()
                        .is_some_and(|body| body.get("tools").is_none())
            })
            .count();
        if probes == 8 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let recorded = mock.recorded();
    let models: Vec<_> = recorded
        .iter()
        .filter(|request| request.method == "GET" && request.path.ends_with("/models"))
        .collect();
    assert!(
        !models.is_empty(),
        "the daemon asked the endpoint what it serves"
    );
    assert_eq!(
        models[0].header("authorization"),
        Some("Bearer sk-daemon"),
        "the catalog request carries the bearer token"
    );

    let chat: Vec<&Value> = recorded
        .iter()
        .filter(|request| request.method == "POST")
        .filter_map(|request| request.body.as_ref())
        .collect();
    let probes: Vec<&&Value> = chat
        .iter()
        .filter(|body| body.get("tools").is_none())
        .collect();
    assert_eq!(
        probes.len(),
        9,
        "one control probe and eight effort candidates"
    );
    for probe in &probes {
        assert_eq!(probe["stream"], Value::Null, "a probe is unary");
        assert_eq!(probe["max_tokens"], json!(96));
        assert_eq!(
            probe["messages"][0]["content"],
            json!("Think it through, then answer: what is 17*23?")
        );
    }

    let turns: Vec<&Value> = chat
        .iter()
        .filter(|body| body.get("tools").is_some())
        .copied()
        .collect();
    assert_eq!(
        turns.len(),
        3,
        "two model calls for the first turn, one for the second"
    );
    for turn in &turns {
        assert_eq!(
            turn["model"],
            json!("wire-model"),
            "the model was discovered from the endpoint"
        );
        assert_eq!(
            turn["reasoning_effort"],
            json!("high"),
            "failed probes leave the default effort in force"
        );
    }
    assert_eq!(
        turn_user_texts(turns[0]),
        vec!["read note.txt"],
        "the first turn opens on its prompt"
    );
    assert_eq!(
        turn_roles(turns[1]),
        vec!["system", "user", "assistant", "tool"],
        "the tool result goes back to the endpoint"
    );
    assert!(
        message_text(&turns[1]["messages"][3]).contains("DAEMON_NOTE"),
        "the file the tool read is in the result"
    );
    assert_eq!(
        turn_roles(turns[2]),
        vec!["system", "user", "assistant", "tool", "assistant", "user"],
        "the second turn carries the first turn's call, result and answer, then its prompt"
    );
    assert_eq!(
        turn_user_texts(turns[2]),
        vec!["read note.txt", "Look into Y"]
    );

    daemon.stop().await;
}

fn turn_roles(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|message| message["role"].as_str().unwrap_or_default().to_owned())
        .collect()
}

fn turn_user_texts(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter(|message| message["role"] == json!("user"))
        .map(message_text)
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

fn effort_profile(effort: Option<&str>) -> MockResponse {
    let reply = |reasoning: usize, content: usize| {
        Reply::text("a".repeat(content))
            .with_reasoning("t".repeat(reasoning))
            .into()
    };
    match effort {
        None | Some("none") => reply(0, 10),
        Some("minimal") => reply(5, 10),
        Some("low" | "medium") => reply(40, 10),
        Some("high") => reply(120, 10),
        Some("xhigh") => MockResponse::Http {
            status: 400,
            body: r#"{"error":"unknown effort"}"#.to_owned(),
        },
        Some("max") => reply(200, 10),
        Some(_) => MockResponse::Http {
            status: 400,
            body: r#"{"error":"unexpected effort"}"#.to_owned(),
        },
    }
}

#[tokio::test]
async fn a_probed_effort_is_cached_and_used_without_probing_again_after_a_restart() {
    let mock = MockLlm::start_dynamic("wire-model", |_request, body| {
        if body.get("tools").is_some() {
            return Reply::text("cached effort answer").into();
        }
        effort_profile(body.get("reasoning_effort").and_then(Value::as_str))
    })
    .await;
    let provider: Arc<dyn Provider> =
        Arc::new(OpenAiProvider::new(mock.endpoint(), "sk-daemon").expect("provider"));
    let again = Arc::clone(&provider);
    let daemon = Daemon::with_provider(provider, |cfg| {
        cfg.model = String::new();
    })
    .await;
    let cache = daemon.root().join("state/efforts.json");
    for _ in 0..500 {
        if cache.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(cache.exists(), "the probed levels are cached");

    let mut wire = daemon.client().await;
    let session = create(&mut wire, &daemon.root().to_string_lossy()).await;
    call(
        &mut wire,
        2,
        "turn.start",
        json!({"session_id": session, "prompt": "first turn", "detach": false}),
    )
    .await;
    wait_completed_turns(&mut wire, &session, 1).await;

    let probe_count = |mock: &MockLlm| {
        mock.recorded()
            .into_iter()
            .filter(|request| {
                request.method == "POST"
                    && request
                        .body
                        .as_ref()
                        .is_some_and(|body| body.get("tools").is_none())
            })
            .count()
    };
    assert_eq!(probe_count(&mock), 9, "the first start probed once");
    let turns: Vec<Value> = mock
        .requests()
        .into_iter()
        .filter(|body| body.get("tools").is_some())
        .collect();
    assert_eq!(
        turns.last().expect("a turn")["reasoning_effort"],
        json!("none"),
        "the probed default effort is sent on the turn"
    );
    let saved = std::fs::read_to_string(&cache).expect("cache contents");
    assert!(
        saved.contains("none") && saved.contains("high"),
        "the cache holds the probed levels: {saved}"
    );

    let daemon = daemon.restart(again).await;
    let mut wire = daemon.client().await;
    let session = create(&mut wire, &daemon.root().to_string_lossy()).await;
    call(
        &mut wire,
        2,
        "turn.start",
        json!({"session_id": session, "prompt": "after restart", "detach": false}),
    )
    .await;
    wait_completed_turns(&mut wire, &session, 1).await;

    assert_eq!(
        probe_count(&mock),
        9,
        "a restart reads the cache instead of probing the endpoint again"
    );
    let turns: Vec<Value> = mock
        .requests()
        .into_iter()
        .filter(|body| body.get("tools").is_some())
        .collect();
    assert_eq!(
        turns.last().expect("a turn")["reasoning_effort"],
        json!("none"),
        "the cached default effort is still sent"
    );
    daemon.stop().await;
}
