//! a scripted openai-compatible endpoint over real http for wire-level tests.
//!
//! the app talks to a model through http and server-sent events, so a test of what the
//! model sees has to go through that same path rather than a provider double: this serves
//! `GET /models` and `POST /chat/completions` on loopback, records every request body and
//! replays one scripted reply per call, streamed or unary as the request asked.
#![allow(dead_code, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// one tool call a scripted reply asks the model to make.
#[derive(Clone, Debug)]
pub struct MockToolCall {
    /// the call id the provider hands back.
    pub id: String,
    /// the tool the model names.
    pub name: String,
    /// the arguments as json text.
    pub arguments: String,
}

/// one assistant reply the mock endpoint answers with.
#[derive(Clone, Debug)]
pub struct Reply {
    /// the assistant text, streamed in parts when long enough to split.
    pub text: String,
    /// the tool calls the reply makes, if any.
    pub tool_calls: Vec<MockToolCall>,
    /// the prompt tokens the reply reports.
    pub prompt_tokens: u64,
    /// the completion tokens the reply reports.
    pub completion_tokens: u64,
}

impl Default for Reply {
    fn default() -> Self {
        Self {
            text: String::new(),
            tool_calls: Vec::new(),
            prompt_tokens: 10,
            completion_tokens: 2,
        }
    }
}

impl Reply {
    /// a reply that says `text`.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// a reply that calls a tool with json `arguments`.
    #[must_use]
    pub fn tool_call(id: impl Into<String>, name: impl Into<String>, arguments: &Value) -> Self {
        Self::default().with_tool_call(id, name, arguments)
    }

    /// adds a tool call to this reply.
    #[must_use]
    pub fn with_tool_call(
        mut self,
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: &Value,
    ) -> Self {
        self.tool_calls.push(MockToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.to_string(),
        });
        self
    }

    /// adds assistant text to this reply.
    #[must_use]
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    /// sets the usage this reply reports.
    #[must_use]
    pub const fn with_usage(mut self, prompt_tokens: u64, completion_tokens: u64) -> Self {
        self.prompt_tokens = prompt_tokens;
        self.completion_tokens = completion_tokens;
        self
    }

    /// the finish reason the reply carries.
    const fn finish_reason(&self) -> &'static str {
        if self.tool_calls.is_empty() {
            "stop"
        } else {
            "tool_calls"
        }
    }
}

struct State {
    /// the model id the endpoint serves.
    model: String,
    /// the replies not yet consumed.
    script: Mutex<VecDeque<Reply>>,
    /// every chat completion request body the endpoint received, in order.
    requests: Mutex<Vec<Value>>,
}

/// a scripted openai-compatible endpoint on loopback.
pub struct MockLlm {
    endpoint: String,
    state: Arc<State>,
}

impl MockLlm {
    /// starts an endpoint serving `model` and replaying `script`, one reply per call.
    pub async fn start(model: &str, script: Vec<Reply>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock endpoint");
        let port = listener.local_addr().expect("mock address").port();
        let state = Arc::new(State {
            model: model.to_owned(),
            script: Mutex::new(script.into()),
            requests: Mutex::new(Vec::new()),
        });
        let served = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let state = Arc::clone(&served);
                tokio::spawn(async move {
                    serve(socket, state).await;
                });
            }
        });
        Self {
            endpoint: format!("http://127.0.0.1:{port}/v1"),
            state,
        }
    }

    /// the base url an openai-compatible client points at.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// appends a reply to the script.
    pub fn push(&self, reply: Reply) {
        self.state.script.lock().expect("script").push_back(reply);
    }

    /// every chat completion request body received so far, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<Value> {
        self.state.requests.lock().expect("requests").clone()
    }
}

async fn serve(mut socket: tokio::net::TcpStream, state: Arc<State>) {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 8192];
    let header_end = loop {
        let read = match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let request_line = head.lines().next().unwrap_or_default();
    let method = request_line
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_owned();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => buf.extend_from_slice(&chunk[..read]),
        }
    }
    let end = (header_end + length).min(buf.len());
    let raw = &buf[header_end.min(end)..end];

    if method == "GET" && path.trim_end_matches('/').ends_with("/models") {
        let body = json!({
            "object": "list",
            "data": [{
                "id": state.model,
                "object": "model",
                "context_length": 1_000_000,
            }],
        });
        write_json(&mut socket, &body).await;
        return;
    }

    let request: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
    state
        .requests
        .lock()
        .expect("requests")
        .push(request.clone());
    let reply = state
        .script
        .lock()
        .expect("script")
        .pop_front()
        .unwrap_or_else(|| Reply::text("ok"));
    if request.get("stream").and_then(Value::as_bool) == Some(true) {
        write_sse(&mut socket, &state.model, &reply).await;
    } else {
        write_json(&mut socket, &unary(&state.model, &reply)).await;
    }
}

async fn write_json(socket: &mut tokio::net::TcpStream, body: &Value) {
    let raw = body.to_string();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        raw.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(raw.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn write_sse(socket: &mut tokio::net::TcpStream, model: &str, reply: &Reply) {
    let chunks = sse_chunks(model, reply);
    let body = sse(&chunks);
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(body.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// the streamed events one reply becomes: text split into parts when long enough, then any
/// tool calls, with the finish reason and usage on the last event.
fn sse_chunks(model: &str, reply: &Reply) -> Vec<Value> {
    let mut deltas: Vec<Value> = split_text(&reply.text)
        .into_iter()
        .map(|part| json!({"role": "assistant", "content": part}))
        .collect();
    if !reply.tool_calls.is_empty() {
        let calls: Vec<Value> = reply
            .tool_calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                json!({
                    "index": index,
                    "id": call.id,
                    "type": "function",
                    "function": {"name": call.name, "arguments": call.arguments},
                })
            })
            .collect();
        deltas.push(json!({"role": "assistant", "content": null, "tool_calls": calls}));
    }
    if deltas.is_empty() {
        deltas.push(json!({"role": "assistant", "content": ""}));
    }
    let last = deltas.len().saturating_sub(1);
    deltas
        .into_iter()
        .enumerate()
        .map(|(index, delta)| {
            let mut payload = json!({
                "id": "chatcmpl-wire",
                "object": "chat.completion.chunk",
                "created": 0,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": delta,
                    "finish_reason": Value::Null,
                }],
            });
            if index == last {
                payload["choices"][0]["finish_reason"] = json!(reply.finish_reason());
                payload["usage"] = json!({
                    "prompt_tokens": reply.prompt_tokens,
                    "completion_tokens": reply.completion_tokens,
                    "total_tokens": reply.prompt_tokens + reply.completion_tokens,
                });
            }
            payload
        })
        .collect()
}

/// the unary chat completion for the same reply, for a non-streaming call.
fn unary(model: &str, reply: &Reply) -> Value {
    let mut message = json!({
        "role": "assistant",
        "content": if reply.text.is_empty() { Value::Null } else { json!(reply.text) },
    });
    if !reply.tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(
            reply
                .tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {"name": call.name, "arguments": call.arguments},
                    })
                })
                .collect(),
        );
    }
    json!({
        "id": "chatcmpl-wire",
        "object": "chat.completion",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": reply.finish_reason(),
        }],
        "usage": {
            "prompt_tokens": reply.prompt_tokens,
            "completion_tokens": reply.completion_tokens,
            "total_tokens": reply.prompt_tokens + reply.completion_tokens,
        },
    })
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

/// splits a long reply into parts on char boundaries, so a test exercises assembly of
/// deltas rather than a single chunk.
fn split_text(text: &str) -> Vec<String> {
    let count = text.chars().count();
    if count <= 60 {
        return vec![text.to_owned()];
    }
    let cuts: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .collect();
    let third = count / 3;
    let two_thirds = (count * 2) / 3;
    let at_third = cuts.get(third).copied().unwrap_or(text.len());
    let at_two_thirds = cuts.get(two_thirds).copied().unwrap_or(text.len());
    let cuts = [0, at_third, at_two_thirds, text.len()];
    cuts.windows(2)
        .filter_map(|pair| {
            let (start, end) = (pair[0], pair[1]);
            (start < end).then(|| text[start..end].to_owned())
        })
        .collect()
}
