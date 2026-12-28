//! the encrypted tcp listener: tls 1.3 with raw public key identity.
//!
//! a unix socket is authenticated by its permissions and checked by peer uid. a tcp connection
//! has neither, so identity moves into the handshake: every connection is authenticated by
//! `sa_transport` before a frame is read, and a key the allowlist does not name never reaches
//! the connection loop.

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use sa_core::dispatcher::Dispatcher;
use sa_core::manager::Manager;
use sa_transport::{Allowlist, Identity};
use tokio::net::TcpListener;

/// a bound tcp listener and the identity and allowlist it answers with.
pub struct Listener {
    incoming: TcpListener,
    identity: Arc<Identity>,
    allowlist: Allowlist,
}

/// binds the encrypted listener on `addr`.
///
/// the daemon's identity is read from `identity_path` and created on first run; the allowlist
/// is read from `allowlist_path` on every handshake, so a device can be trusted or dropped
/// without restarting the daemon.
pub fn bind(addr: SocketAddr, identity_path: &Path, allowlist_path: &Path) -> io::Result<Listener> {
    let identity = Identity::load_or_create(identity_path)?;
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    Ok(Listener {
        incoming: TcpListener::from_std(listener)?,
        identity: Arc::new(identity),
        allowlist: Allowlist::new(allowlist_path),
    })
}

impl Listener {
    /// the address actually bound, with a requested port of zero resolved.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.incoming.local_addr()
    }

    /// the daemon's public key as the hex text a client pins.
    #[must_use]
    pub fn public_hex(&self) -> String {
        self.identity.public_hex()
    }

    /// accepts one connection and serves it in the background, returning the peer's address.
    ///
    /// the handshake is bounded by the same deadline as the first frame: a peer that opens a
    /// socket and stalls must not hold a task open for ever.
    pub async fn accept(
        &self,
        dispatcher: Arc<Dispatcher>,
        manager: Arc<Manager>,
    ) -> io::Result<SocketAddr> {
        let (stream, peer) = self.incoming.accept().await?;
        let identity = Arc::clone(&self.identity);
        let allowlist = self.allowlist.clone();
        tokio::spawn(async move {
            let accepted = tokio::time::timeout(
                crate::conn::HANDSHAKE_TIMEOUT,
                sa_transport::accept(stream, &identity, &allowlist),
            )
            .await;
            let tls = match accepted {
                Ok(Ok((tls, key))) => {
                    tracing::debug!(%peer, key = %sa_transport::to_hex(&key), "admitted device");
                    tls
                }
                Ok(Err(err)) => {
                    tracing::debug!(%peer, %err, "refused tcp connection");
                    return;
                }
                Err(_) => {
                    tracing::debug!(%peer, "tls handshake timed out");
                    return;
                }
            };
            if let Err(err) = crate::conn::serve(tls, dispatcher, manager).await {
                tracing::debug!(%peer, %err, "connection closed");
            }
        });
        Ok(peer)
    }
}
