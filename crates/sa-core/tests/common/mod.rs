//! a scripted openai-compatible endpoint over real http for wire-level tests.
//!
//! the app talks to a model through http and server-sent events, so a test of what the
//! model sees has to go through that same path rather than a provider double: this serves
//! `GET /models` and `POST /chat/completions` on loopback, records every request and
//! replays a scripted or dynamic reply, streamed or unary as the request asked. the
//! recorded requests keep method, path and headers as well as the json body, so the whole
//! wire contract is assertable, not just the messages.
#![expect(
    clippy::indexing_slicing,
    dead_code,
    reason = "shared test helper is used by only some integration tests"
)]
#![expect(clippy::expect_used, reason = "tests assert by panicking")]
#![expect(
    clippy::needless_pass_by_value,
    reason = "test helper takes owned values for readability"
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// one recorded http request to the mock endpoint.
#[derive(Clone, Debug)]
pub struct HttpRequest {
    /// the http method.
    pub method: String,
    /// the request path, query included when present.
    pub path: String,
    /// the headers, names lowercased.
    pub headers: Vec<(String, String)>,
    /// the parsed json body, when the request carried one.
    pub body: Option<Value>,
}

impl HttpRequest {
    /// one request header, case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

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
    /// the assistant reasoning, streamed before the text.
    pub reasoning: String,
    /// the tool calls the reply makes, if any.
    pub tool_calls: Vec<MockToolCall>,
    /// the prompt tokens the reply reports.
    pub prompt_tokens: u64,
    /// the completion tokens the reply reports.
    pub completion_tokens: u64,
    /// the cached input tokens the reply reports.
    pub cached_tokens: u64,
    /// an explicit finish reason, overriding the one derived from the calls.
    pub finish_reason: Option<String>,
    /// stream a tool call's arguments in two deltas rather than one.
    pub fragment_tool_calls: bool,
}

impl Default for Reply {
    fn default() -> Self {
        Self {
            text: String::new(),
            reasoning: String::new(),
            tool_calls: Vec::new(),
            prompt_tokens: 10,
            completion_tokens: 2,
            cached_tokens: 0,
            finish_reason: None,
            fragment_tool_calls: false,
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

    /// adds a tool call carrying raw arguments text, valid json or not.
    #[must_use]
    pub fn with_raw_tool_call(
        mut self,
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        self.tool_calls.push(MockToolCall {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        });
        self
    }

    /// adds assistant text to this reply.
    #[must_use]
    pub fn with_text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }

    /// adds reasoning text before the answer.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        self.reasoning = reasoning.into();
        self
    }

    /// sets the usage this reply reports.
    #[must_use]
    pub const fn with_usage(mut self, prompt_tokens: u64, completion_tokens: u64) -> Self {
        self.prompt_tokens = prompt_tokens;
        self.completion_tokens = completion_tokens;
        self
    }

    /// sets the cached input tokens this reply reports.
    #[must_use]
    pub const fn with_cached_tokens(mut self, cached_tokens: u64) -> Self {
        self.cached_tokens = cached_tokens;
        self
    }

    /// forces the finish reason this reply carries.
    #[must_use]
    pub fn with_finish_reason(mut self, reason: impl Into<String>) -> Self {
        self.finish_reason = Some(reason.into());
        self
    }

    /// splits a tool call's arguments over two streamed deltas.
    #[must_use]
    pub const fn with_fragmented_tool_calls(mut self) -> Self {
        self.fragment_tool_calls = true;
        self
    }

    /// the finish reason the reply carries.
    fn finish_reason(&self) -> String {
        if let Some(reason) = &self.finish_reason {
            return reason.clone();
        }
        if self.tool_calls.is_empty() {
            "stop".to_owned()
        } else {
            "tool_calls".to_owned()
        }
    }
}

/// one scripted response from the mock endpoint.
#[derive(Clone, Debug)]
pub enum MockResponse {
    /// a reply assembled into sse chunks or one unary body from `Reply`.
    Reply(Reply),
    /// exact streamed chunk payloads; `data: [DONE]` is appended.
    Sse(Vec<Value>),
    /// exact sse body, for malformed, empty or truncated streams.
    RawSse(String),
    /// exact json body for a unary call.
    Unary(Value),
    /// an http error with a status and body.
    Http {
        /// the status code.
        status: u16,
        /// the response body.
        body: String,
    },
}

impl From<Reply> for MockResponse {
    fn from(reply: Reply) -> Self {
        Self::Reply(reply)
    }
}

type DynamicResponder = dyn Fn(&HttpRequest, &Value) -> MockResponse + Send + Sync;

enum Source {
    Script(VecDeque<MockResponse>),
    Dynamic(Arc<DynamicResponder>),
}

struct State {
    /// the model id the endpoint serves.
    model: String,
    /// every request the endpoint received, in order.
    requests: Mutex<Vec<HttpRequest>>,
    /// the raw `(status, body)` the models endpoint answers with.
    models: Mutex<(u16, String)>,
    /// where chat replies come from.
    source: Mutex<Source>,
}

/// a scripted openai-compatible endpoint on loopback.
pub struct MockLlm {
    endpoint: String,
    state: Arc<State>,
}

impl MockLlm {
    /// starts an endpoint serving `model` and replaying `script`, one reply per call.
    pub async fn start(model: &str, script: Vec<Reply>) -> Self {
        Self::start_with(model, script.into_iter().map(MockResponse::from).collect()).await
    }

    /// starts an endpoint replaying responses that may be raw or failed as well as replies.
    pub async fn start_with(model: &str, script: Vec<MockResponse>) -> Self {
        Self::spawn(
            model,
            Source::Script(script.into()),
            default_models_body(model),
        )
        .await
    }

    /// starts an endpoint whose reply is computed from each request, for tests that need
    /// different answers for concurrent or parameterised calls such as effort probes.
    pub async fn start_dynamic<
        F: Fn(&HttpRequest, &Value) -> MockResponse + Send + Sync + 'static,
    >(
        model: &str,
        responder: F,
    ) -> Self {
        Self::spawn(
            model,
            Source::Dynamic(Arc::new(responder)),
            default_models_body(model),
        )
        .await
    }

    async fn spawn(model: &str, source: Source, models: Value) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock endpoint");
        let port = listener.local_addr().expect("mock address").port();
        let state = Arc::new(State {
            model: model.to_owned(),
            requests: Mutex::new(Vec::new()),
            models: Mutex::new((200, models.to_string())),
            source: Mutex::new(source),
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

    /// sets the json body the models endpoint answers with.
    pub fn set_models_body(&self, body: Value) {
        *self.state.models.lock().expect("models") = (200, body.to_string());
    }

    /// makes the models endpoint fail with a status and body.
    pub fn set_models_error(&self, status: u16, body: &str) {
        *self.state.models.lock().expect("models") = (status, body.to_owned());
    }

    /// the base url an openai-compatible client points at.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// appends a reply to the script.
    pub fn push(&self, reply: Reply) {
        if let Source::Script(script) = &mut *self.state.source.lock().expect("source") {
            script.push_back(reply.into());
        }
    }

    /// every chat completion request body received so far, in order.
    #[must_use]
    pub fn requests(&self) -> Vec<Value> {
        self.recorded()
            .into_iter()
            .filter(|request| {
                request.method == "POST" && request.path.ends_with("/chat/completions")
            })
            .filter_map(|request| request.body)
            .collect()
    }

    /// every http request the endpoint received, in order.
    #[must_use]
    pub fn recorded(&self) -> Vec<HttpRequest> {
        self.state.requests.lock().expect("requests").clone()
    }
}

fn default_models_body(model: &str) -> Value {
    json!({
        "object": "list",
        "data": [{
            "id": model,
            "object": "model",
            "context_length": 1_000_000,
        }],
    })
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
            break pos.saturating_add(4);
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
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
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        })
        .collect();
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end.saturating_add(length) {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => buf.extend_from_slice(&chunk[..read]),
        }
    }
    let end = header_end.saturating_add(length).min(buf.len());
    let raw = &buf[header_end.min(end)..end];
    let body = if raw.is_empty() {
        None
    } else {
        serde_json::from_slice(raw).ok()
    };
    let request = HttpRequest {
        method,
        path,
        headers,
        body: body.clone(),
    };
    state
        .requests
        .lock()
        .expect("requests")
        .push(request.clone());

    if request.method == "GET" && request.path.trim_end_matches('/').ends_with("/models") {
        let (status, body) = state.models.lock().expect("models").clone();
        write_reply(&mut socket, status, "application/json", &body).await;
        return;
    }

    if request.method != "POST" || !request.path.ends_with("/chat/completions") {
        write_reply(
            &mut socket,
            404,
            "application/json",
            "{\"error\":\"not found\"}",
        )
        .await;
        return;
    }

    let request_body = body.unwrap_or(Value::Null);
    let response = {
        let mut source = state.source.lock().expect("source");
        match &mut *source {
            Source::Script(script) => script
                .pop_front()
                .unwrap_or_else(|| Reply::text("ok").into()),
            Source::Dynamic(responder) => responder(&request, &request_body),
        }
    };
    let streaming = request_body.get("stream").and_then(Value::as_bool) == Some(true);
    match response {
        MockResponse::Http { status, body } => {
            write_reply(&mut socket, status, "application/json", &body).await;
        }
        MockResponse::Unary(body) => {
            write_reply(&mut socket, 200, "application/json", &body.to_string()).await;
        }
        MockResponse::Reply(reply) => {
            if streaming {
                write_sse(&mut socket, &sse(&sse_chunks(&state.model, &reply))).await;
            } else {
                write_reply(
                    &mut socket,
                    200,
                    "application/json",
                    &unary(&state.model, &reply).to_string(),
                )
                .await;
            }
        }
        MockResponse::Sse(chunks) => {
            write_sse(&mut socket, &sse(&chunks)).await;
        }
        MockResponse::RawSse(raw) => {
            write_reply(&mut socket, 200, "text/event-stream", &raw).await;
        }
    }
}

async fn write_reply(
    socket: &mut tokio::net::TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap_or(());
    socket.write_all(body.as_bytes()).await.unwrap_or(());
    socket.shutdown().await.unwrap_or(());
}

async fn write_sse(socket: &mut tokio::net::TcpStream, body: &str) {
    write_reply(socket, 200, "text/event-stream", body).await;
}

/// the streamed events one reply becomes: reasoning first, then text in parts, then tool
/// calls, and a final chunk carrying the finish reason and usage.
#[expect(
    clippy::integer_division,
    reason = "splitting a fixture argument in half; the divisor is the constant 2"
)]
fn sse_chunks(model: &str, reply: &Reply) -> Vec<Value> {
    let mut events: Vec<Value> = Vec::new();
    for part in split_text(&reply.reasoning) {
        events.push(delta_chunk(model, json!({"reasoning_content": part})));
    }
    for part in split_text(&reply.text) {
        events.push(delta_chunk(model, json!({"content": part})));
    }
    if !reply.tool_calls.is_empty() {
        if reply.fragment_tool_calls
            && reply.tool_calls.len() == 1
            && reply.tool_calls[0].arguments.len() > 1
        {
            let call = &reply.tool_calls[0];
            let split = call
                .arguments
                .char_indices()
                .nth(call.arguments.chars().count() / 2)
                .map_or(call.arguments.len(), |(index, _)| index);
            let (first, second) = call.arguments.split_at(split);
            events.push(delta_chunk(
                model,
                json!({"tool_calls": [{
                    "index": 0,
                    "id": call.id,
                    "type": "function",
                    "function": {"name": call.name, "arguments": first},
                }]}),
            ));
            if !second.is_empty() {
                events.push(delta_chunk(
                    model,
                    json!({"tool_calls": [{
                        "index": 0,
                        "function": {"arguments": second},
                    }]}),
                ));
            }
        } else {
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
            events.push(delta_chunk(
                model,
                json!({"content": null, "tool_calls": calls}),
            ));
        }
    }
    if events.is_empty() {
        events.push(delta_chunk(model, json!({"content": ""})));
    }
    let mut last = json!({
        "id": "chatcmpl-wire",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": reply.finish_reason(),
        }],
        "usage": usage(reply),
    });
    if reply.cached_tokens == 0 {
        if let Some(usage) = last.get_mut("usage").and_then(Value::as_object_mut) {
            usage.remove("prompt_tokens_details");
        }
    }
    events.push(last);
    events
}

fn delta_chunk(model: &str, delta: Value) -> Value {
    json!({
        "id": "chatcmpl-wire",
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": Value::Null,
        }],
    })
}

/// the usage object both reply shapes carry.
fn usage(reply: &Reply) -> Value {
    json!({
        "prompt_tokens": reply.prompt_tokens,
        "completion_tokens": reply.completion_tokens,
        "total_tokens": reply.prompt_tokens.saturating_add(reply.completion_tokens),
        "prompt_tokens_details": {"cached_tokens": reply.cached_tokens},
    })
}

/// the unary chat completion for the same reply, for a non-streaming call.
fn unary(model: &str, reply: &Reply) -> Value {
    let mut message = json!({
        "role": "assistant",
        "content": if reply.text.is_empty() { Value::Null } else { json!(reply.text) },
    });
    if !reply.reasoning.is_empty() {
        message["reasoning_content"] = json!(reply.reasoning);
    }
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
    let mut usage = usage(reply);
    if reply.cached_tokens == 0 {
        if let Some(object) = usage.as_object_mut() {
            object.remove("prompt_tokens_details");
        }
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
        "usage": usage,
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
#[expect(
    clippy::integer_division,
    reason = "splitting a fixture text into thirds; the divisors are the constants 3"
)]
fn split_text(text: &str) -> Vec<String> {
    let count = text.chars().count();
    if count <= 60 {
        return vec![text.to_owned()];
    }
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .collect();
    let at_third = boundaries.get(count / 3).copied().unwrap_or(text.len());
    let at_two_thirds = boundaries
        .get(count.saturating_mul(2) / 3)
        .copied()
        .unwrap_or(text.len());
    let cuts = [0, at_third, at_two_thirds, text.len()];
    cuts.windows(2)
        .filter_map(|pair| {
            let (start, end) = (pair[0], pair[1]);
            (start < end)
                .then(|| text.get(start..end).map(str::to_owned))
                .flatten()
        })
        .collect()
}
