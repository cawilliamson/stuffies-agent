//! per-connection loop: peer credentials, framing, dispatch, notification push.

use std::io;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use sa_core::dispatcher::{ConnState, Dispatcher};
use sa_core::manager::Manager;
use sa_proto::error::{code, RpcError};
use sa_proto::rpc::{Request, Response};
use sa_proto::MAX_LINE_LEN;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, LinesCodec};

/// deadline for the mandatory first frame.
pub const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// why a connection ended before serving.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ConnError {
    /// the socket failed to read or write.
    #[error("io: {0}")]
    Io(#[from] io::Error),
    /// the first frame was not `hello` within [`HANDSHAKE_TIMEOUT`].
    #[error("client did not send hello within {}s", HANDSHAKE_TIMEOUT.as_secs())]
    HandshakeTimeout,
    /// a line could not be framed or parsed.
    #[error("framing: {0}")]
    Framing(String),
}

/// reads the peer uid from the accepted socket, before any frame is read.
pub fn peer_uid(stream: &StdUnixStream) -> io::Result<u32> {
    let cred = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .map_err(|err| io::Error::from_raw_os_error(err as i32))?;
    Ok(cred.uid())
}

fn codec() -> LinesCodec {
    LinesCodec::new_with_max_length(MAX_LINE_LEN)
}

fn encode(response: &Response) -> io::Result<String> {
    serde_json::to_string(response)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
}

/// the transport a connection is carried on: any byte stream, so a unix socket, a tcp
/// connection and an in-process socketpair are served by the same loop.
pub trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Transport for T {}

/// writes one error frame and closes. used when a connection is refused before dispatch.
pub async fn reject<S: Transport>(stream: S, error: RpcError) -> Result<(), ConnError> {
    let mut framed = Framed::new(stream, codec());
    let response = encode(&Response::err(None, error))?;
    framed
        .send(response)
        .await
        .map_err(|err| ConnError::Framing(err.to_string()))
}

/// serves one client until it disconnects or a protocol error closes the connection.
pub async fn serve<S: Transport>(
    stream: S,
    dispatcher: Arc<Dispatcher>,
    manager: Arc<Manager>,
) -> Result<(), ConnError> {
    let (conn_id, mut notifications) = manager
        .register_connection()
        .map_err(|e| ConnError::Framing(e.to_string()))?;

    let result = serve_inner(stream, &dispatcher, conn_id, &mut notifications).await;
    // a shell opened on this connection goes with it: no client can be left typing into a
    // terminal whose owner has gone, and nothing is left running on the daemon's host.
    dispatcher.close_terminals(conn_id);
    manager.drop_connection(conn_id);
    result
}

async fn serve_inner<S: Transport>(
    stream: S,
    dispatcher: &Dispatcher,
    conn_id: u64,
    notifications: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
) -> Result<(), ConnError> {
    let mut framed = Framed::new(stream, codec());
    let mut state = ConnState::new(conn_id);
    let mut first = true;

    loop {
        let next = if first {
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, framed.next()).await {
                Ok(next) => next,
                Err(_) => return Err(ConnError::HandshakeTimeout),
            }
        } else {
            tokio::select! {
                frame = framed.next() => frame,
                Some(notification) = notifications.recv() => {
                    framed
                        .send(notification.to_string())
                        .await
                        .map_err(|err| ConnError::Framing(err.to_string()))?;
                    continue;
                }
            }
        };
        first = false;

        let Some(frame) = next else { break };

        let line = match frame {
            Ok(line) => line,
            Err(err) => {
                let error = RpcError::new(code::LINE_TOO_LONG, format!("line too long: {err}"));
                drop(framed.send(encode(&Response::err(None, error))?).await);
                return Err(ConnError::Framing(err.to_string()));
            }
        };

        // two different answers, and a client can tell them apart: a line that is not json
        // is a parse error, while a line that is json but not a request this protocol
        // defines (a missing or wrong `jsonrpc`, no `method`, an id of the wrong shape) is
        // an invalid request.
        let value: serde_json::Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(err) => {
                let error = RpcError::new(code::PARSE_ERROR, format!("parse error: {err}"));
                drop(framed.send(encode(&Response::err(None, error))?).await);
                return Err(ConnError::Framing(err.to_string()));
            }
        };
        let request: Request = match serde_json::from_value(value) {
            Ok(request) => request,
            Err(err) => {
                let error = RpcError::new(code::INVALID_REQUEST, format!("invalid request: {err}"));
                drop(framed.send(encode(&Response::err(None, error))?).await);
                return Err(ConnError::Framing(err.to_string()));
            }
        };

        if let Some(response) = dispatcher.handle(&mut state, request) {
            framed
                .send(encode(&response)?)
                .await
                .map_err(|err| ConnError::Framing(err.to_string()))?;
        }
    }

    Ok(())
}
