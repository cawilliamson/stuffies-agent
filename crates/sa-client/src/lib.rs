//! typed client library: connect, handshake, call.
//!
//! this is the only thing a client needs. it holds no authority: it is a cache
//! with a cursor.

use std::path::Path;

use futures_util::{SinkExt, StreamExt};
use sa_proto::error::RpcError;
use sa_proto::rpc::{
    HelloParams, HelloResult, Id, PingResult, Request, Response, DAEMON_VERSION, PROTOCOL_VERSION,
};
use sa_proto::MAX_LINE_LEN;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio_util::codec::{Framed, LinesCodec};

/// the byte stream a client speaks over: any connected stream, unix or encrypted tcp.
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// why a client call failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ClientError {
    /// the socket could not be reached or read.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// the daemon answered with an rpc error.
    #[error("rpc: {0}")]
    Rpc(#[from] RpcError),
    /// the daemon's answer did not match the method's result shape.
    #[error("protocol: {0}")]
    Protocol(String),
    /// the daemon closed the connection before answering.
    #[error("daemon closed the connection")]
    Closed,
    /// the daemon did not answer within [`CALL_TIMEOUT`].
    #[error("no answer to {method} within {}s", after.as_secs())]
    Timeout {
        /// the method that was waited on.
        method: String,
        /// how long the call waited.
        after: std::time::Duration,
    },
    /// the encrypted handshake failed: a refused key, an unacceptable peer, a broken stream.
    #[error("transport: {0}")]
    Transport(#[from] sa_transport::TransportError),
}

/// how long a call waits for its answer.
///
/// every method answers promptly: a slow operation is a turn, and a turn is a notification
/// stream rather than a reply. so a call that waits this long is waiting on a daemon that has
/// stopped answering, and the caller is better told than left holding.
pub const CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// connects to the daemon socket without any framing, for byte relays such as `sa rpc`.
pub async fn connect_raw(path: &Path) -> Result<UnixStream, ClientError> {
    Ok(UnixStream::connect(path).await?)
}

/// the encrypted byte stream to a daemon over tcp.
///
/// `identity` names this device and `pinned` is the daemon's public key; a daemon that does
/// not hold `pinned` is refused during the handshake, before a frame is read.
pub async fn connect_remote(
    addr: &str,
    identity: &sa_transport::Identity,
    pinned: &[u8],
) -> Result<Box<dyn Stream>, ClientError> {
    let stream = tokio::net::TcpStream::connect(addr).await?;
    let tls = sa_transport::connect(stream, identity, pinned).await?;
    Ok(Box::new(tls))
}

/// a connection to the daemon: one framed stream, a request counter and a timeout.
///
/// the stream is boxed so a unix socket, an encrypted tcp connection and a test's in-process
/// socketpair are all driven by this one client.
pub struct Client {
    framed: Framed<Box<dyn Stream>, LinesCodec>,
    next_id: i64,
    /// notifications that arrived while a call was waiting for its answer.
    queued: std::collections::VecDeque<serde_json::Value>,
    /// answers that outlived the call that asked for them, by request id.
    ///
    /// a reply dropped here is a caller that asked a question and can never read the answer:
    /// `request()` exists so a caller can send without waiting, and its answer arrives while
    /// some other call is in flight.
    unmatched: std::collections::BTreeMap<i64, serde_json::Value>,
    timeout: std::time::Duration,
    /// the daemon process this client is attached to, filled in by `handshake`.
    instance_id: String,
}

impl Client {
    /// connects to the daemon socket.
    pub async fn connect(path: &Path) -> Result<Self, ClientError> {
        Ok(Self::from_stream(connect_raw(path).await?))
    }

    /// connects to a daemon over tcp, completing the encrypted handshake before any frame is
    /// read. `identity` names this device; `pinned` is the daemon's public key.
    pub async fn connect_tcp(
        addr: &str,
        identity: &sa_transport::Identity,
        pinned: &[u8],
    ) -> Result<Self, ClientError> {
        Ok(Self::from_stream(
            connect_remote(addr, identity, pinned).await?,
        ))
    }

    /// a client over an already-connected stream, for tests that serve both ends of a
    /// socketpair.
    #[must_use]
    pub fn from_stream<S: Stream + 'static>(stream: S) -> Self {
        Self {
            framed: Framed::new(
                Box::new(stream),
                LinesCodec::new_with_max_length(MAX_LINE_LEN),
            ),
            next_id: 0,
            queued: std::collections::VecDeque::new(),
            unmatched: std::collections::BTreeMap::new(),
            timeout: CALL_TIMEOUT,
            instance_id: String::new(),
        }
    }

    /// a client that gives up on a call after `timeout`.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// performs the mandatory `hello` handshake.
    pub async fn handshake(&mut self, client: &str) -> Result<HelloResult, ClientError> {
        let params = HelloParams::new(PROTOCOL_VERSION, client, DAEMON_VERSION);
        let value = self
            .call(
                "hello",
                serde_json::to_value(params).map_err(|e| ClientError::Protocol(e.to_string()))?,
            )
            .await?;
        let result: HelloResult =
            serde_json::from_value(value).map_err(|e| ClientError::Protocol(e.to_string()))?;
        // a daemon built from different code is a different program. saying so here turns a
        // mystery into a one-line answer.
        if !result.build_rev.is_empty()
            && result.build_rev != "unknown"
            && result.build_rev != sa_proto::BUILD_REV
        {
            return Err(ClientError::Protocol(format!(
                "build mismatch: daemon is {} (v{}), client is {} (v{}); restart the daemon",
                result.build_rev,
                result.version,
                sa_proto::BUILD_REV,
                DAEMON_VERSION
            )));
        }
        self.instance_id = result.instance_id.clone();
        Ok(result)
    }

    /// the daemon process this client handshook with, or `""` before `handshake`.
    #[must_use]
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// sends a request and waits for its response, queueing notifications that arrive in
    /// the meantime so the caller can render them afterwards.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value, ClientError> {
        let id = self.request(method, params).await?;
        // an answer that arrived before this call asked for it is this call's answer.
        if let Some(ready) = self.unmatched.remove(&id) {
            return answer(ready);
        }
        // one deadline for the whole call, not one per read: a daemon that keeps talking must
        // not be able to hold the caller open a frame at a time.
        let deadline = tokio::time::Instant::now().checked_add(self.timeout);
        loop {
            // read the socket, never the queue: a queued notification is not this call's
            // response, and reading it back from the queue spins forever.
            let left = deadline.map_or(self.timeout, |deadline| {
                deadline.saturating_duration_since(tokio::time::Instant::now())
            });
            let value = match tokio::time::timeout(left, self.read_frame()).await {
                Ok(frame) => frame?,
                Err(_) => {
                    return Err(ClientError::Timeout {
                        method: method.to_owned(),
                        after: self.timeout,
                    })
                }
            };
            // a notification is rendered later, by whatever draws the session.
            if value.get("method").is_some() {
                self.queued.push_back(value);
                continue;
            }
            let Some(other) = value.get("id").and_then(Value::as_i64) else {
                // neither a notification nor an answer: reading it as this call's answer would
                // hand back something else's reply.
                continue;
            };
            if other == id {
                return answer(value);
            }
            // somebody else's answer. kept rather than dropped, because the caller that asked
            // for it is still entitled to it.
            self.unmatched.insert(other, value);
        }
    }

    /// sends a request without waiting for its response.
    pub async fn request(&mut self, method: &str, params: Value) -> Result<i64, ClientError> {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        let request = Request::new(Id::Number(id), method, Some(params));
        let line =
            serde_json::to_string(&request).map_err(|e| ClientError::Protocol(e.to_string()))?;
        self.framed
            .send(line)
            .await
            .map_err(|e| ClientError::Protocol(e.to_string()))?;
        Ok(id)
    }

    /// one raw frame from the daemon: a notification or an answer.
    pub async fn next_frame(&mut self) -> Result<Value, ClientError> {
        if let Some(queued) = self.queued.pop_front() {
            return Ok(queued);
        }
        // an answer kept for a caller that timed out is still a frame on this connection.
        if let Some((_id, kept)) = self.unmatched.pop_first() {
            return Ok(kept);
        }
        self.read_frame().await
    }

    /// one frame straight off the socket, bypassing anything already queued.
    async fn read_frame(&mut self) -> Result<Value, ClientError> {
        let raw = self
            .framed
            .next()
            .await
            .ok_or(ClientError::Closed)?
            .map_err(|e| ClientError::Protocol(e.to_string()))?;
        serde_json::from_str(&raw).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    /// the next notification, keeping answers that arrive out of band.
    pub async fn next_notification(&mut self) -> Result<Value, ClientError> {
        loop {
            let value = if let Some(queued) = self.queued.pop_front() {
                queued
            } else {
                self.read_frame().await?
            };
            if value.get("method").is_some() {
                return Ok(value);
            }
            // a reply nobody is waiting on any more: kept, not discarded.
            if let Some(id) = value.get("id").and_then(Value::as_i64) {
                self.unmatched.insert(id, value);
            }
        }
    }

    /// handshake and ping the daemon.
    pub async fn ping(&mut self) -> Result<PingResult, ClientError> {
        let value = self
            .call("ping", Value::Object(serde_json::Map::new()))
            .await?;
        serde_json::from_value(value).map_err(|e| ClientError::Protocol(e.to_string()))
    }
}

/// the value a response frame carries, or the error it named.
fn answer(value: serde_json::Value) -> Result<Value, ClientError> {
    let response: Response =
        serde_json::from_value(value).map_err(|e| ClientError::Protocol(e.to_string()))?;
    response.into_result().map_err(ClientError::from)
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};

    /// a notification that arrives before the response must not stop `call` from
    /// finding it. the previous implementation pushed the frame back onto `queued`
    /// and then read it from there again, spinning without ever touching the socket.
    #[tokio::test]
    async fn call_skips_a_notification_and_still_returns_its_response() {
        let (ours, theirs) = UnixStream::pair().expect("socketpair");
        tokio::spawn(async move {
            let mut server = Framed::new(theirs, LinesCodec::new_with_max_length(MAX_LINE_LEN));
            let request: Value =
                serde_json::from_str(&server.next().await.expect("frame").expect("line"))
                    .expect("json");
            let id = request.get("id").cloned().expect("id");
            server
                .send(r#"{"jsonrpc":"2.0","method":"event","params":{}}"#.to_owned())
                .await
                .expect("notify");
            server
                .send(
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"ok": true}})
                        .to_string(),
                )
                .await
                .expect("respond");
        });

        let mut client = Client::from_stream(ours);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.call("ping", serde_json::json!({})),
        )
        .await
        .expect("call must not spin on the notification")
        .expect("response");
        assert_eq!(result, serde_json::json!({"ok": true}));

        // and the notification is still available to render.
        let queued = client
            .next_notification()
            .await
            .expect("queued notification");
        assert_eq!(
            queued.get("method").and_then(Value::as_str),
            Some("event"),
            "the notification is kept for rendering"
        );
    }

    /// a daemon that stops answering must not hold the caller for ever: every method replies
    /// promptly, so a call that waits is waiting on something that has wedged.
    #[tokio::test]
    async fn a_call_that_is_never_answered_gives_up() {
        let (ours, theirs) = UnixStream::pair().expect("socketpair");
        // hold the other end open and never answer.
        tokio::spawn(async move {
            let mut server = Framed::new(theirs, LinesCodec::new_with_max_length(MAX_LINE_LEN));
            let _ = server.next().await;
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });

        let mut client =
            Client::from_stream(ours).with_timeout(std::time::Duration::from_millis(50));
        let error = client
            .call("ping", serde_json::json!({}))
            .await
            .expect_err("an unanswered call must not hang");
        assert!(matches!(error, ClientError::Timeout { .. }), "{error}");
    }

    /// an answer that arrives after its caller gave up is kept, not dropped: dropping it left
    /// a caller that used `request()` with a reply it could never read.
    #[tokio::test]
    async fn a_late_answer_is_kept_rather_than_dropped() {
        let (ours, theirs) = UnixStream::pair().expect("socketpair");
        tokio::spawn(async move {
            let mut server = Framed::new(theirs, LinesCodec::new_with_max_length(MAX_LINE_LEN));
            let request: Value =
                serde_json::from_str(&server.next().await.expect("frame").expect("line"))
                    .expect("json");
            let id = request.get("id").cloned().expect("id");
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
            server
                .send(
                    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {"late": true}})
                        .to_string(),
                )
                .await
                .expect("respond");
        });

        let mut client =
            Client::from_stream(ours).with_timeout(std::time::Duration::from_millis(20));
        assert!(client.call("ping", serde_json::json!({})).await.is_err());

        // the answer arrives on the next read, and is still the answer.
        let late = tokio::time::timeout(std::time::Duration::from_secs(2), client.next_frame())
            .await
            .expect("the late answer is kept")
            .expect("a frame");
        assert_eq!(late.pointer("/result/late"), Some(&serde_json::json!(true)));
    }
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod build_tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};

    /// answers the handshake with a daemon built from a different commit.
    async fn handshake_against(build_rev: &str) -> Result<HelloResult, ClientError> {
        let (ours, theirs) = UnixStream::pair().expect("socketpair");
        let rev = build_rev.to_owned();
        tokio::spawn(async move {
            let mut server = Framed::new(theirs, LinesCodec::new_with_max_length(MAX_LINE_LEN));
            let request: Value =
                serde_json::from_str(&server.next().await.expect("frame").expect("line"))
                    .expect("json");
            let id = request.get("id").cloned().expect("id");
            let reply = serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"protocol": PROTOCOL_VERSION, "version": "0.1.0", "build_rev": rev},
            });
            server.send(reply.to_string()).await.expect("respond");
        });

        let mut client = Client::from_stream(ours);
        client.handshake("test").await
    }

    #[tokio::test]
    async fn a_daemon_built_from_another_commit_is_refused() {
        let error = handshake_against("deadbeefcafe")
            .await
            .expect_err("a different build must not be accepted");
        let text = error.to_string();
        assert!(text.contains("build mismatch"), "{text}");
        assert!(text.contains("deadbeefcafe"), "names the daemon: {text}");
        assert!(
            text.contains(sa_proto::BUILD_REV),
            "names the client: {text}"
        );
    }

    #[tokio::test]
    async fn a_daemon_from_the_same_commit_is_accepted() {
        let result = handshake_against(sa_proto::BUILD_REV)
            .await
            .expect("the same build must be accepted");
        assert_eq!(result.build_rev, sa_proto::BUILD_REV);
    }

    #[tokio::test]
    async fn a_daemon_that_does_not_say_its_build_is_accepted() {
        // an older daemon sends no revision at all; refusing it would break every upgrade.
        let result = handshake_against("")
            .await
            .expect("an unstated build is not a mismatch");
        assert_eq!(result.build_rev, "", "an unstated build stays empty");
    }
}
