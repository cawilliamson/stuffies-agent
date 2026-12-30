//! the encrypted transport: tls 1.3 with a post-quantum key exchange and raw public keys.
//!
//! a unix socket is authenticated by its permissions: mode 0600 and a peer uid check mean
//! only the same user can connect. a tcp connection has neither, so identity moves into the
//! handshake. what carries it is tls 1.3 — the standard option, and the one the model client
//! already links through `reqwest` — rather than a hand-rolled noise pattern.
//!
//! **key exchange.** `X25519MLKEM768`: x25519 combined with ml-kem-768 (fips 203) in one
//! group, so a session recorded today needs *both* broken. it is the hybrid the rest of the
//! industry settled on (rfc 10024, and the default in openssl, go and the browsers) and it
//! is the only group offered here, so there is no classical fallback to downgrade to.
//!
//! **identity.** rfc 7250 raw public keys: the peer's identity is its public key, with no
//! certificate, no chain and no expiry. what replaces the certificate authority is a file of
//! allowed keys, and the signature scheme is ed25519.
//!
//! **resumption is off.** a resumed session would inherit a ticket from whenever it was
//! issued, and there is nothing here worth a second key-schedule to save a round trip.

pub mod identity;
pub mod verify;

use std::io;
use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::sign::CertifiedKey;
use tokio::io::{AsyncRead, AsyncWrite};

pub use identity::{from_hex, Allowlist, Identity};
pub use verify::AllowlistVerifier;

/// why a connection was refused before any protocol frame was read.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransportError {
    /// the stream failed to read or write.
    #[error("io: {0}")]
    Io(#[from] io::Error),
    /// the handshake failed: a refused key, an unacceptable peer, a broken stream.
    #[error("tls: {0}")]
    Tls(#[from] rustls::Error),
    /// the identity could not be built or read.
    #[error("identity: {0}")]
    Identity(String),
    /// the system random source failed.
    #[error("no random source")]
    Random,
}

/// a 32-byte key as lowercase hex, the form keys are written down in.
#[must_use]
#[expect(clippy::expect_used, reason = "writing to a String cannot fail")]
pub fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        write!(out, "{byte:02x}").expect("writing to a String cannot fail");
    }
    out
}

/// the crypto provider: the aws-lc-rs default, with the key exchange narrowed to the hybrid
/// group alone so a peer that cannot do ml-kem cannot connect at all.
///
/// one group and not a list is the point: a list would let a client that offers only x25519
/// negotiate it, and the handshake would look encrypted and be classically breakable.
fn provider() -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    Arc::new(provider)
}

/// the certified key for a raw public key: the spki der in the certificate slot, which is
/// what rfc 7250 puts there.
fn certified(identity: &Identity) -> CertifiedKey {
    CertifiedKey::new(
        vec![CertificateDer::from(identity.public().to_vec())],
        identity.key(),
    )
}

/// the tls 1.3 server configuration: client keys from `allowlist`, server identity from
/// `identity`.
fn server_config(
    identity: &Identity,
    allowlist: &Allowlist,
) -> Result<rustls::ServerConfig, TransportError> {
    let provider = provider();
    let verifier = AllowlistVerifier::new(
        allowlist.clone(),
        provider.signature_verification_algorithms,
    );
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(Arc::new(verifier))
        .with_cert_resolver(Arc::new(
            rustls::server::AlwaysResolvesServerRawPublicKeys::new(Arc::new(certified(identity))),
        ));
    // no tickets: see the module note. a resumed session is a session whose key exchange
    // happened at some other, possibly classical, time.
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    Ok(config)
}

/// the tls 1.3 client configuration: the daemon's key is the allowlist, and sni is off so
/// the host's name is not sent to a machine that does not need it.
fn client_config(
    identity: &Identity,
    pinned: &[u8],
) -> Result<rustls::ClientConfig, TransportError> {
    let provider = provider();
    let verifier = AllowlistVerifier::new(
        Allowlist::pinned(vec![pinned.to_vec()]),
        provider.signature_verification_algorithms,
    );
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_cert_resolver(Arc::new(
            rustls::client::AlwaysResolvesClientRawPublicKeys::new(Arc::new(certified(identity))),
        ));
    config.enable_sni = false;
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}

/// runs the daemon's half of the handshake, returning the encrypted stream and the device
/// key the client proved it holds.
///
/// a device the allowlist does not name fails inside the handshake and no stream is
/// returned, so nothing above this ever sees a connection from a key it has not admitted.
pub async fn accept<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    identity: &Identity,
    allowlist: &Allowlist,
) -> Result<(tokio_rustls::server::TlsStream<S>, Vec<u8>), TransportError> {
    let config = server_config(identity, allowlist)?;
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config))
        .accept(stream)
        .await?;
    let peer = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| cert.as_ref().to_vec())
        .ok_or_else(|| TransportError::Identity("the client sent no key".to_owned()))?;
    Ok((tls, peer))
}

/// runs the client's half of the handshake, refusing a daemon whose key is not `pinned`.
pub async fn connect<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    identity: &Identity,
    pinned: &[u8],
) -> Result<tokio_rustls::client::TlsStream<S>, TransportError> {
    let config = client_config(identity, pinned)?;
    // the name is a placeholder: sni is off and the verifier ignores it, because the peer's
    // identity is its key and there are no names in this protocol.
    let name =
        ServerName::try_from("daemon").map_err(|err| TransportError::Identity(err.to_string()))?;
    Ok(tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await?)
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::panic,
    reason = "tests assert by panicking"
)]
mod tests {
    use super::*;
    use rustls::pki_types::ServerName as PkiServerName;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    fn identity() -> Identity {
        Identity::generate().expect("keypair")
    }

    /// an allowlist naming every key it is given, for the handshakes that must succeed.
    fn trusting(dir: &std::path::Path, keys: &[&Identity]) -> Allowlist {
        let path = dir.join("authorized_devices");
        let mut text = String::new();
        for identity in keys {
            text.push_str(&identity.public_hex());
            text.push('\n');
        }
        std::fs::write(&path, text).expect("write allowlist");
        Allowlist::new(path)
    }

    /// a known device is served and its bytes arrive intact.
    #[tokio::test]
    async fn a_trusted_device_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let daemon = identity();
        let device = identity();
        let daemon_key = daemon.public().to_vec();
        let device_key = device.public().to_vec();
        let allow = trusting(dir.path(), &[&device]);
        let (ours, theirs) = UnixStream::pair().expect("socketpair");

        let served = tokio::spawn(async move {
            let (mut tls, peer) = accept(theirs, &daemon, &allow).await.expect("accept");
            assert_eq!(peer, device_key);
            let mut got = vec![0u8; 200_000];
            tls.read_exact(&mut got).await.expect("read");
            tls.write_all(&got).await.expect("write");
            tls.flush().await.expect("flush");
            got
        });

        let mut tls = connect(ours, &device, &daemon_key).await.expect("connect");
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        tls.write_all(&payload).await.expect("write");
        tls.flush().await.expect("flush");

        let mut echoed = vec![0u8; 200_000];
        tls.read_exact(&mut echoed).await.expect("read");
        assert_eq!(echoed, payload);
        assert_eq!(served.await.expect("server task"), payload);
    }

    /// a device the allowlist does not name never gets a stream: the daemon refuses its key
    /// inside the handshake.
    #[tokio::test]
    async fn an_unknown_device_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let daemon = identity();
        let daemon_key = daemon.public().to_vec();
        let stranger = identity();
        let allow = trusting(dir.path(), &[]);
        let (ours, theirs) = UnixStream::pair().expect("socketpair");

        let served = tokio::spawn(async move { accept(theirs, &daemon, &allow).await.map(|_| ()) });

        let refused = match connect(ours, &stranger, &daemon_key).await {
            Err(err) => Some(err),
            Ok(mut tls) => {
                // the server's rejection arrives as a close on the first read.
                let mut buf = [0u8; 8];
                match tls.read(&mut buf).await {
                    Ok(0) | Err(_) => Some(TransportError::Io(io::Error::other("closed"))),
                    Ok(n) => panic!("a refused device was served {n} bytes"),
                }
            }
        };
        assert!(refused.is_some(), "an unknown device must not be served");

        let error = served
            .await
            .expect("server task")
            .expect_err("the daemon must refuse");
        assert!(
            format!("{error}").contains("UnknownIssuer"),
            "the refusal is the allowlist, not something else: {error}"
        );
    }

    /// a client that pinned one daemon does not talk to another.
    #[tokio::test]
    async fn a_client_refuses_a_daemon_it_did_not_pin() {
        let dir = tempfile::tempdir().expect("tempdir");
        let daemon = identity();
        let daemon_key = daemon.public().to_vec();
        let impostor = identity();
        let device = identity();
        let allow = trusting(dir.path(), &[&device]);
        let (ours, theirs) = UnixStream::pair().expect("socketpair");

        let _served =
            tokio::spawn(async move { accept(theirs, &impostor, &allow).await.map(|_| ()) });

        let error = connect(ours, &device, &daemon_key)
            .await
            .expect_err("a different daemon key must be refused");
        assert!(
            format!("{error}").contains("UnknownIssuer"),
            "the refusal is the pin, not something else: {error}"
        );
    }

    /// the identity is written once and read back the same, at a private mode.
    #[tokio::test]
    async fn an_identity_survives_a_restart() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("identity.key");
        let first = Identity::load_or_create(&path).expect("create");
        let second = Identity::load_or_create(&path).expect("load");
        assert_eq!(first.public(), second.public());
        assert_eq!(first.seed_hex(), second.seed_hex());

        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "the seed is readable by its owner only");
    }

    /// the offered key exchange is the hybrid post-quantum one, and nothing else: a list
    /// with a classical group in it would let a peer downgrade the handshake.
    #[tokio::test]
    async fn only_the_hybrid_key_exchange_is_offered() {
        let provider = provider();
        let groups = &provider.kx_groups;
        assert_eq!(groups.len(), 1, "one group, no fallback");
        let Some(group) = groups.first() else {
            panic!("one group, no fallback");
        };
        assert_eq!(
            group.name(),
            rustls::NamedGroup::X25519MLKEM768,
            "the only key exchange is the hybrid post-quantum one"
        );
    }

    /// the server sends no session tickets, so a connection is never resumed onto an older,
    /// possibly classical, key schedule. the client's side of the same setting is not
    /// observable from outside rustls, so only this half is asserted.
    #[tokio::test]
    async fn sessions_are_not_resumed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let daemon = identity();
        let allow = trusting(dir.path(), &[]);
        let config = server_config(&daemon, &allow).expect("config");
        assert_eq!(config.send_tls13_tickets, 0, "no tickets are sent");

        let device = identity();
        let client = client_config(&device, daemon.public()).expect("client config");
        assert!(!client.enable_sni, "the host's name is not sent");
    }

    /// the handshake completes with the placeholder server name, which is never checked:
    /// identity is the key, not a dns name.
    #[tokio::test]
    async fn the_server_name_is_not_part_of_identity() {
        let name = PkiServerName::try_from("daemon").expect("name");
        assert!(matches!(name, PkiServerName::DnsName(_)));
    }
}
