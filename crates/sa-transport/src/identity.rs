//! device identity: a long-lived ed25519 keypair and the list of keys a daemon trusts.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::pki_types::PrivatePkcs8KeyDer;
use rustls::sign::SigningKey;

use crate::TransportError;

/// the rfc 8410 pkcs#8 wrapper around a 32-byte ed25519 seed: the algorithm identifier for
/// ed25519, then the seed as a nested octet string. rustls loads a signing key from pkcs#8,
/// so a fresh key is a seed with these sixteen bytes in front of it.
const PKCS8_PREFIX: [u8; 16] = [
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];

/// a device's static signing key: the ed25519 key that names it on the wire.
///
/// the public half is derived from the seed rather than stored beside it, so a file that
/// cannot disagree with itself cannot be half-rewritten either.
pub struct Identity {
    seed: Vec<u8>,
    /// the subject public key info der, which is what a raw public key carries and what an
    /// allowlist line names.
    public: Vec<u8>,
    key: Arc<dyn SigningKey>,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // never the seed: a debug print ends up in a log.
        f.debug_struct("Identity")
            .field("public", &crate::to_hex(&self.public))
            .finish_non_exhaustive()
    }
}

impl Identity {
    /// generates a fresh keypair.
    #[expect(
        clippy::map_err_ignore,
        reason = "the platform random failure is a unit struct with no cause to keep"
    )]
    pub fn generate() -> Result<Self, TransportError> {
        let mut seed = vec![0u8; 32];
        crate::provider()
            .secure_random
            .fill(&mut seed)
            .map_err(|_| TransportError::Random)?;
        Self::from_seed(seed)
    }

    /// reads the identity at `path`.
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let seed = from_hex(text.trim())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "identity is not hex"))?;
        Self::from_seed(seed).map_err(io::Error::other)
    }

    /// reads the identity at `path`, writing a new one at mode 0600 if there is none yet.
    pub fn load_or_create(path: &Path) -> io::Result<Self> {
        if path.exists() {
            return Self::load(path);
        }
        let identity = Self::generate().map_err(io::Error::other)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // the seed is the whole of this device's identity: written at a mode that is closed
        // to everyone but its owner before it holds anything.
        write_private(path, identity.seed_hex().as_bytes())?;
        Ok(identity)
    }

    /// the key that names this device on the wire, as subject public key info der.
    #[must_use]
    pub fn public(&self) -> &[u8] {
        &self.public
    }

    /// the public key as the hex text an allowlist line holds.
    #[must_use]
    pub fn public_hex(&self) -> String {
        crate::to_hex(&self.public)
    }

    /// the seed as hex text, the form the identity file stores.
    #[must_use]
    pub fn seed_hex(&self) -> String {
        crate::to_hex(&self.seed)
    }

    /// the key rustls signs handshakes with.
    pub(crate) fn key(&self) -> Arc<dyn SigningKey> {
        Arc::clone(&self.key)
    }

    fn from_seed(seed: Vec<u8>) -> Result<Self, TransportError> {
        if seed.len() != 32 {
            return Err(TransportError::Identity(format!(
                "an ed25519 seed is 32 bytes, not {}",
                seed.len()
            )));
        }
        let mut pkcs8 = Vec::with_capacity(PKCS8_PREFIX.len().saturating_add(seed.len()));
        pkcs8.extend_from_slice(&PKCS8_PREFIX);
        pkcs8.extend_from_slice(&seed);
        let key = rustls::crypto::aws_lc_rs::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(pkcs8))
            .map_err(|err| TransportError::Identity(err.to_string()))?;
        let public = key
            .public_key()
            .ok_or_else(|| TransportError::Identity("the key has no public half".to_owned()))?
            .as_ref()
            .to_vec();
        Ok(Self { seed, public, key })
    }
}

/// the keys a daemon answers to: one hex public key per line, re-read on every handshake so
/// a device can be trusted or dropped without restarting the daemon.
///
/// a client pins one key in memory instead. the two are the same question with different
/// storage, so they are the same type.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Allowlist {
    /// keys read from a file, one hex public key per line.
    File(PathBuf),
    /// keys held in memory, for a client that pinned the daemon it expects.
    Keys(Vec<Vec<u8>>),
}

impl Allowlist {
    /// the allowlist kept at `path`. a missing file trusts nobody.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self::File(path.into())
    }

    /// an allowlist of exactly these keys.
    #[must_use]
    pub const fn pinned(keys: Vec<Vec<u8>>) -> Self {
        Self::Keys(keys)
    }

    /// whether `public` is named in the allowlist.
    #[must_use]
    pub fn allows(&self, public: &[u8]) -> bool {
        match self {
            Self::Keys(keys) => keys.iter().any(|key| key == public),
            Self::File(path) => {
                let Ok(text) = std::fs::read_to_string(path) else {
                    return false;
                };
                let wanted = crate::to_hex(public);
                text.lines().any(|line| {
                    line.split_whitespace()
                        .next()
                        .is_some_and(|key| key.eq_ignore_ascii_case(&wanted))
                })
            }
        }
    }
}

/// writes `body` to `path` at mode 0600, replacing whatever is there.
fn write_private(path: &Path, body: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(body)?;
    file.write_all(b"\n")?;
    // an existing file keeps its old mode through a truncating open, so set it explicitly.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

/// decodes hex text into bytes, or `None` when it is not one.
#[must_use]
pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}
