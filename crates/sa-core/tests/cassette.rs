//! recorded provider traffic: a turn replays offline from a committed cassette.
#![allow(clippy::expect_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rig_cassette::http::{CassetteMode, CassetteSpec, ProviderCassette, RecordVia};
use sa_core::agent::{Agent, BoxFuture, EventSink, ToolExecutor, ToolOutcome, TurnRequest};
use sa_core::llm::{OpenAiProvider, Provider, ToolCall, ToolSpec};
use sa_core::store::StoreError;
use serde_json::{json, Value};

const MODEL: &str = "cassette-model";

#[derive(Default)]
struct RecordingSink {
    events: std::sync::Mutex<Vec<(String, Value)>>,
}

impl EventSink for RecordingSink {
    fn append(&self, kind: &str, payload: &Value) -> Result<u64, StoreError> {
        self.events
            .lock()
            .map_err(|_| StoreError::Lock)?
            .push((kind.to_owned(), payload.clone()));
        Ok(0)
    }

    fn is_cancelled(&self) -> bool {
        false
    }
}

struct NoteTool;

impl ToolExecutor for NoteTool {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "read".to_owned(),
            description: "read a file".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
        }]
    }

    fn execute(&self, _call: ToolCall) -> BoxFuture<'_, Result<ToolOutcome, String>> {
        Box::pin(async {
            Ok(ToolOutcome {
                output: "note content".to_owned(),
                exit_code: None,
                images: Vec::new(),
            })
        })
    }
}

/// a local upstream that answers the openai chat-completions wire: one tool call, then a
/// final sentence. used only while recording a cassette.
struct MockUpstream {
    url: String,
    requests: Arc<AtomicUsize>,
}

impl MockUpstream {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock");
        let port = listener.local_addr().expect("addr").port();
        let requests = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&requests);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let count = Arc::clone(&count);
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    let header_end = loop {
                        let read = socket.read(&mut chunk).await.expect("read");
                        if read == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + length {
                        let read = socket.read(&mut chunk).await.expect("read body");
                        if read == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..read]);
                    }
                    let path = headers
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path.ends_with("/models") {
                        let body = json!({
                            "object": "list",
                            "data": [{"id": MODEL, "object": "model", "context_length": 128_000}]
                        })
                        .to_string();
                        let reply = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(reply.as_bytes()).await;
                        return;
                    }
                    let number = count.fetch_add(1, Ordering::SeqCst);
                    let body = if number == 0 {
                        sse(&[json!({
                            "id": "chatcmpl-cassette",
                            "object": "chat.completion.chunk",
                            "created": 0,
                            "model": MODEL,
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "role": "assistant",
                                    "content": null,
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_1",
                                        "type": "function",
                                        "function": {"name": "read", "arguments": "{\"path\":\"note.txt\"}"}
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }],
                            "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12}
                        })])
                    } else {
                        sse(&[json!({
                            "id": "chatcmpl-cassette",
                            "object": "chat.completion.chunk",
                            "created": 0,
                            "model": MODEL,
                            "choices": [{
                                "index": 0,
                                "delta": {"role": "assistant", "content": "all done"},
                                "finish_reason": "stop"
                            }],
                            "usage": {"prompt_tokens": 12, "completion_tokens": 2, "total_tokens": 14}
                        })])
                    };
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            requests,
        }
    }
}

fn sse(chunks: &[Value]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        out.push_str("data: ");
        out.push_str(&chunk.to_string());
        out.push_str("\n\n");
    }
    out.push_str("data: [DONE]\n\n");
    out
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("cassettes")
        .join("openai")
        .join("agent-turn.yaml")
}

fn request() -> TurnRequest {
    TurnRequest {
        turn_id: "t1".to_owned(),
        prompt: "check note.txt".to_owned(),
        model: MODEL.to_owned(),
        workspace: "/tmp/cassette-ws".to_owned(),
        history: Vec::new(),
        compaction_summary: None,
        context: None,
        max_tokens: None,
        reasoning_effort: None,
        continue_final: false,
        spill_dir: None,
        images: Vec::new(),
    }
}

/// the recorded turn replays from the cassette without contacting a provider: the same
/// two exchanges answer, the tool runs, and the run finishes on the recorded sentence.
/// set `RIG_PROVIDER_TEST_MODE=record` with a live upstream to refresh the fixture.
#[tokio::test]
async fn a_recorded_turn_replays_without_a_provider() {
    let recording = std::env::var("RIG_PROVIDER_TEST_MODE").is_ok_and(|mode| mode == "record");
    let upstream = if recording {
        Some(MockUpstream::start().await)
    } else {
        None
    };
    let upstream_url = upstream.as_ref().map_or_else(
        || "https://api.openai.com/v1".to_owned(),
        |up| up.url.clone(),
    );
    let path = fixture_path();
    if recording {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture dir");
    }
    let mode = if recording {
        CassetteMode::Record
    } else {
        CassetteMode::Replay
    };
    let cassette = ProviderCassette::start_at(
        RecordVia::Proxy,
        "openai",
        CassetteSpec::new("agent-turn").exact_matched(),
        &upstream_url,
        mode,
        path,
    )
    .await;

    let provider = OpenAiProvider::new(cassette.base_url(), cassette.api_key("OPENAI_API_TOKEN"))
        .expect("provider");
    let sink = Arc::new(RecordingSink::default());
    let agent = Agent::new(
        Arc::new(provider) as Arc<dyn Provider>,
        Arc::new(NoteTool),
        Arc::clone(&sink) as Arc<dyn EventSink>,
    );
    let outcome = agent.run_turn(request()).await.expect("turn");
    cassette.finish().await;

    assert_eq!(outcome.text, "all done");
    let events = sink.events.lock().expect("events");
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert!(kinds.contains(&"tool.completed"), "{kinds:?}");
    let completed = events
        .iter()
        .find(|(kind, _)| kind == "tool.completed")
        .map(|(_, payload)| payload)
        .expect("tool.completed");
    assert_eq!(completed["call_id"], json!("call_1"));
    assert_eq!(completed["output"], json!("note content"));
    if let Some(upstream) = &upstream {
        assert_eq!(upstream.requests.load(Ordering::SeqCst), 2);
    }
}
