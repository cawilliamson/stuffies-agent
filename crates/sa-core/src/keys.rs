//! managed signing and push keys. keys live in one global store and are selected for a
//! project group or one project, then materialised on demand for git commands on a daemon.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// the key store's file name in the config directory.
pub const KEYS_FILE: &str = "keys.json";

/// why a key operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum KeyError {
    /// the request was malformed or the key material was rejected.
    #[error("{0}")]
    Invalid(String),
    /// the filesystem refused an operation.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// the kind of signing/push key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum KeyKind {
    /// an OpenSSH private key, used for ssh push auth and ssh commit signing.
    Ssh,
    /// an ASCII-armoured gpg private key, used for openpgp commit signing.
    Gpg,
}

impl KeyKind {
    /// the lowercase wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::Gpg => "gpg",
        }
    }

    /// parses `ssh` or `gpg`.
    pub fn parse(raw: &str) -> Result<Self, KeyError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ssh" => Ok(Self::Ssh),
            "gpg" => Ok(Self::Gpg),
            other => Err(KeyError::Invalid(format!(
                "key kind {other:?}: expected ssh or gpg"
            ))),
        }
    }
}

/// one stored key, including its private material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct KeyEntry {
    /// the operator-facing unique name.
    pub name: String,
    /// ssh or gpg.
    pub kind: KeyKind,
    /// the private key text as imported.
    pub private_key: String,
    /// the fingerprint computed when the key was validated.
    pub fingerprint: String,
}

impl Default for KeyEntry {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: KeyKind::Ssh,
            private_key: String::new(),
            fingerprint: String::new(),
        }
    }
}

/// the wire summary of a key; never carries private key material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct KeySummary {
    /// the operator-facing unique name.
    pub name: String,
    /// ssh or gpg.
    pub kind: KeyKind,
    /// the fingerprint computed when the key was validated.
    pub fingerprint: String,
    /// the group and project scopes this key is selected for, sorted.
    pub scopes: Vec<String>,
}

/// the key store file shape, also the snapshot synced between daemons.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct KeysConfig {
    /// every configured key, sorted by name.
    pub keys: Vec<KeyEntry>,
    /// key names selected per scope, keyed by `group:<group>` or `project:<group>/<name>`.
    pub scopes: BTreeMap<String, Vec<String>>,
}

impl KeysConfig {
    /// reads keys from `path`; a missing file is an empty store.
    pub fn load_from(path: &Path) -> Result<Self, KeyError> {
        match std::fs::read_to_string(path) {
            Ok(body) => serde_json::from_str(&body)
                .map_err(|err| KeyError::Invalid(format!("{}: {err}", path.display()))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(KeyError::Io(err)),
        }
    }

    /// writes the file atomically with mode 0600.
    pub fn save_to(&self, path: &Path) -> Result<(), KeyError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body =
            serde_json::to_string_pretty(self).map_err(|err| KeyError::Invalid(err.to_string()))?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, format!("{body}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp, path)?;
        Ok(())
    }

    fn summaries(&self) -> Vec<KeySummary> {
        self.keys
            .iter()
            .map(|entry| KeySummary {
                name: entry.name.clone(),
                kind: entry.kind,
                fingerprint: entry.fingerprint.clone(),
                scopes: self
                    .scopes
                    .iter()
                    .filter(|(_, names)| names.iter().any(|name| name == &entry.name))
                    .map(|(scope, _)| scope.clone())
                    .collect(),
            })
            .collect()
    }
}

/// the live key store: configuration, validation and git environment materialisation.
pub struct KeyStore {
    path: Option<PathBuf>,
    key_dir: PathBuf,
    config: Mutex<KeysConfig>,
    materialise: Mutex<()>,
}

impl Default for KeyStore {
    fn default() -> Self {
        Self::empty()
    }
}

impl KeyStore {
    /// a store that holds no keys and writes nothing; for tests with no managed keys.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            path: None,
            key_dir: PathBuf::new(),
            config: Mutex::new(KeysConfig::default()),
            materialise: Mutex::new(()),
        }
    }

    /// opens the store at `path`, materialising private keys under `key_dir`.
    pub fn open(path: PathBuf, key_dir: PathBuf) -> Result<Self, KeyError> {
        let config = KeysConfig::load_from(&path)?;
        Ok(Self {
            path: Some(path),
            key_dir,
            config: Mutex::new(config),
            materialise: Mutex::new(()),
        })
    }

    /// every configured key's summary, without private material.
    pub fn list(&self) -> Result<Vec<KeySummary>, KeyError> {
        let config = self
            .config
            .lock()
            .map_err(|err| KeyError::Invalid(format!("key store lock: {err}")))?;
        Ok(config.summaries())
    }

    /// exports the full snapshot for syncing to another daemon.
    pub fn export(&self) -> Result<KeysConfig, KeyError> {
        let config = self
            .config
            .lock()
            .map_err(|err| KeyError::Invalid(format!("key store lock: {err}")))?;
        Ok(config.clone())
    }

    /// adds or replaces a key. an existing key's material is kept when `private_key` is
    /// empty and the kind is unchanged, so an edit can change name or kind without re-importing.
    pub fn add(&self, mut entry: KeyEntry) -> Result<Vec<KeySummary>, KeyError> {
        entry.name = validate_name(&entry.name)?;
        let mut config = self
            .config
            .lock()
            .map_err(|err| KeyError::Invalid(format!("key store lock: {err}")))?;
        let existing = config
            .keys
            .iter()
            .find(|known| known.name == entry.name)
            .cloned();
        if entry.private_key.trim().is_empty() {
            let Some(existing) = existing else {
                return Err(KeyError::Invalid(
                    "private key material is required for a new key".to_owned(),
                ));
            };
            if existing.kind != entry.kind {
                return Err(KeyError::Invalid(
                    "provide key material when changing the key kind".to_owned(),
                ));
            }
            entry.private_key.clone_from(&existing.private_key);
            entry.fingerprint.clone_from(&existing.fingerprint);
        } else {
            entry.fingerprint = validate_material(entry.kind, &entry.private_key)?;
        }
        if let Some(known) = config
            .keys
            .iter_mut()
            .find(|known| known.name == entry.name)
        {
            *known = entry;
        } else {
            config.keys.push(entry);
        }
        config
            .keys
            .sort_by(|left, right| left.name.cmp(&right.name));
        self.save_file(&config)?;
        Ok(config.summaries())
    }

    /// removes the key named `name` and its selection everywhere.
    pub fn delete(&self, name: &str) -> Result<Vec<KeySummary>, KeyError> {
        let name = name.trim();
        let mut config = self
            .config
            .lock()
            .map_err(|err| KeyError::Invalid(format!("key store lock: {err}")))?;
        let before = config.keys.len();
        config.keys.retain(|key| key.name != name);
        if config.keys.len() == before {
            return Err(KeyError::Invalid(format!("no such key: {name}")));
        }
        for names in config.scopes.values_mut() {
            names.retain(|selected| selected != name);
        }
        config.scopes.retain(|_, names| !names.is_empty());
        self.save_file(&config)?;
        Ok(config.summaries())
    }

    /// replaces the selection for one group or project scope.
    pub fn select(&self, scope: &str, names: Vec<String>) -> Result<Vec<KeySummary>, KeyError> {
        let scope = canonical_scope(scope)?;
        let mut names: Vec<String> = names
            .into_iter()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect();
        names.sort();
        names.dedup();
        let mut config = self
            .config
            .lock()
            .map_err(|err| KeyError::Invalid(format!("key store lock: {err}")))?;
        for name in &names {
            if !config.keys.iter().any(|key| &key.name == name) {
                return Err(KeyError::Invalid(format!("no such key: {name}")));
            }
        }
        if names.is_empty() {
            config.scopes.remove(&scope);
        } else {
            config.scopes.insert(scope, names);
        }
        self.save_file(&config)?;
        Ok(config.summaries())
    }

    /// replaces the store with a validated snapshot, as when one daemon syncs keys to
    /// another.
    pub fn sync(&self, snapshot: KeysConfig) -> Result<Vec<KeySummary>, KeyError> {
        let mut keys = Vec::with_capacity(snapshot.keys.len());
        let mut seen = HashSet::new();
        for mut entry in snapshot.keys {
            entry.name = validate_name(&entry.name)?;
            if !seen.insert(entry.name.clone()) {
                return Err(KeyError::Invalid(format!(
                    "duplicate key name: {}",
                    entry.name
                )));
            }
            entry.fingerprint = validate_material(entry.kind, &entry.private_key)?;
            keys.push(entry);
        }
        keys.sort_by(|left, right| left.name.cmp(&right.name));
        let mut scopes = BTreeMap::new();
        for (raw_scope, mut names) in snapshot.scopes {
            let scope = canonical_scope(&raw_scope)?;
            names.sort();
            names.dedup();
            for name in &names {
                if !seen.contains(name) {
                    return Err(KeyError::Invalid(format!(
                        "scope {scope} names unknown key: {name}"
                    )));
                }
            }
            if !names.is_empty() {
                scopes.insert(scope, names);
            }
        }
        let config = KeysConfig { keys, scopes };
        let mut guard = self
            .config
            .lock()
            .map_err(|err| KeyError::Invalid(format!("key store lock: {err}")))?;
        self.save_file(&config)?;
        *guard = config.clone();
        Ok(config.summaries())
    }

    fn save_file(&self, config: &KeysConfig) -> Result<(), KeyError> {
        if let Some(path) = &self.path {
            config.save_to(path)?;
        }
        Ok(())
    }

    /// the git environment for a project, materialising each selected key under the
    /// runtime key directory. project selections win over group selections.
    pub fn git_env(
        &self,
        workspace: &Path,
        projects_dir: &Path,
    ) -> Result<Vec<(String, String)>, KeyError> {
        let config = self
            .config
            .lock()
            .map_err(|err| KeyError::Invalid(format!("key store lock: {err}")))?
            .clone();
        if config.keys.is_empty() || config.scopes.is_empty() {
            return Ok(Vec::new());
        }
        let project = crate::project::containing(projects_dir, workspace);
        let mut applicable: Vec<(u8, &KeyEntry)> = Vec::new();
        let Some(project) = project.as_ref() else {
            return Ok(Vec::new());
        };
        for entry in &config.keys {
            let project_scope = format!("project:{}", project.key());
            let group_scope = format!("group:{}", project.group);
            let rank = if config
                .scopes
                .get(&project_scope)
                .is_some_and(|names| names.iter().any(|name| name == &entry.name))
            {
                Some(1_u8)
            } else if config
                .scopes
                .get(&group_scope)
                .is_some_and(|names| names.iter().any(|name| name == &entry.name))
            {
                Some(2_u8)
            } else {
                None
            };
            if let Some(rank) = rank {
                applicable.push((rank, entry));
            }
        }
        applicable.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.name.cmp(&right.1.name))
        });
        if applicable.is_empty() {
            return Ok(Vec::new());
        }
        let _serial = self
            .materialise
            .lock()
            .map_err(|err| KeyError::Invalid(format!("key materialise lock: {err}")))?;
        let mut env: Vec<(String, String)> = Vec::new();
        let mut ssh_paths: Vec<String> = Vec::new();
        let mut gpg: Option<(PathBuf, String)> = None;
        for (_, entry) in &applicable {
            match entry.kind {
                KeyKind::Ssh => {
                    let path = self.materialise_ssh(entry)?;
                    ssh_paths.push(path.display().to_string());
                }
                KeyKind::Gpg => {
                    if gpg.is_none() {
                        let home = self.materialise_gpg(entry)?;
                        gpg = Some((home, entry.fingerprint.clone()));
                    }
                }
            }
        }
        if !ssh_paths.is_empty() {
            let mut command = String::from("ssh");
            for path in &ssh_paths {
                command.push_str(" -i ");
                command.push_str(&shell_quote(path));
            }
            command.push_str(" -o IdentitiesOnly=yes -o IdentityAgent=none");
            env.push(("GIT_SSH_COMMAND".to_owned(), command));
        }
        let mut git_config: Vec<(&str, String)> = Vec::new();
        if let Some((home, fingerprint)) = gpg {
            env.push(("GNUPGHOME".to_owned(), home.display().to_string()));
            git_config.push(("gpg.format", "openpgp".to_owned()));
            git_config.push(("commit.gpgsign", "true".to_owned()));
            git_config.push(("tag.gpgsign", "true".to_owned()));
            git_config.push(("user.signingkey", fingerprint));
        } else if let Some(ssh) = ssh_paths.first() {
            git_config.push(("gpg.format", "ssh".to_owned()));
            git_config.push(("commit.gpgsign", "true".to_owned()));
            git_config.push(("tag.gpgsign", "true".to_owned()));
            git_config.push(("user.signingkey", ssh.clone()));
        }
        if !git_config.is_empty() {
            env.push(("GIT_CONFIG_COUNT".to_owned(), git_config.len().to_string()));
            for (index, (key, value)) in git_config.into_iter().enumerate() {
                env.push((format!("GIT_CONFIG_KEY_{index}"), key.to_owned()));
                env.push((format!("GIT_CONFIG_VALUE_{index}"), value));
            }
        }
        Ok(env)
    }

    fn key_dir_for(&self, entry: &KeyEntry) -> PathBuf {
        self.key_dir
            .join(format!("{}-{}", entry.kind.as_str(), entry.name))
    }

    fn materialise_ssh(&self, entry: &KeyEntry) -> Result<PathBuf, KeyError> {
        let dir = self.key_dir_for(entry);
        ensure_private_dir(&dir)?;
        let path = dir.join("id");
        write_private(&path, &entry.private_key)?;
        Ok(path)
    }

    fn materialise_gpg(&self, entry: &KeyEntry) -> Result<PathBuf, KeyError> {
        let dir = self.key_dir_for(entry);
        ensure_private_dir(&dir)?;
        let key_file = dir.join("key.asc");
        write_private(&key_file, &entry.private_key)?;
        let home = dir.join("gnupg");
        ensure_private_dir(&home)?;
        let output = Command::new("gpg")
            .arg("--homedir")
            .arg(&home)
            .arg("--batch")
            .arg("--no-tty")
            .arg("--import")
            .arg(&key_file)
            .output()
            .map_err(|err| KeyError::Invalid(format!("gpg: {err}")))?;
        if !output.status.success() {
            return Err(KeyError::Invalid(format!(
                "gpg import failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(home)
    }
}

fn validate_name(raw: &str) -> Result<String, KeyError> {
    let name = raw.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(KeyError::Invalid(
            "key name must be letters, digits, dot, dash or underscore".to_owned(),
        ));
    }
    Ok(name.to_owned())
}

fn canonical_scope(raw: &str) -> Result<String, KeyError> {
    let raw = raw.trim();
    if let Some(group) = raw.strip_prefix("group:") {
        let group = group.trim();
        if valid_component(group) {
            return Ok(format!("group:{group}"));
        }
        return Err(KeyError::Invalid(format!(
            "invalid group scope {raw:?}: expected group:<group>"
        )));
    }
    if let Some(key) = raw.strip_prefix("project:") {
        let (group, name) = crate::project::parse_key(key.trim()).map_err(|err| {
            KeyError::Invalid(format!(
                "invalid project scope {raw:?}: expected project:<group>/<name>: {err}"
            ))
        })?;
        return Ok(format!("project:{group}/{name}"));
    }
    Err(KeyError::Invalid(format!(
        "invalid key scope {raw:?}: expected group:<group> or project:<group>/<name>"
    )))
}

fn valid_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part
            .chars()
            .any(|ch| matches!(ch, '/' | '\\' | '\0') || ch.is_control())
}

fn validate_material(kind: KeyKind, private_key: &str) -> Result<String, KeyError> {
    match kind {
        KeyKind::Ssh => validate_ssh(private_key),
        KeyKind::Gpg => validate_gpg(private_key),
    }
}

fn validate_ssh(private_key: &str) -> Result<String, KeyError> {
    let dir = TempDir::new()?;
    let key_file = dir.path.join("id");
    write_private(&key_file, private_key)?;
    let derived = Command::new("ssh-keygen")
        .args(["-y", "-P", "", "-f"])
        .arg(&key_file)
        .output()
        .map_err(|err| KeyError::Invalid(format!("ssh-keygen: {err}")))?;
    if !derived.status.success() {
        return Err(KeyError::Invalid(format!(
            "ssh key rejected (must be an unencrypted private key): {}",
            String::from_utf8_lossy(&derived.stderr).trim()
        )));
    }
    let pub_file = dir.path.join("id.pub");
    write_private(&pub_file, &String::from_utf8_lossy(&derived.stdout))?;
    let finger = Command::new("ssh-keygen")
        .args(["-lf"])
        .arg(&pub_file)
        .output()
        .map_err(|err| KeyError::Invalid(format!("ssh-keygen: {err}")))?;
    if !finger.status.success() {
        return Err(KeyError::Invalid(format!(
            "ssh fingerprint failed: {}",
            String::from_utf8_lossy(&finger.stderr).trim()
        )));
    }
    let line = String::from_utf8_lossy(&finger.stdout);
    let fingerprint = line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| KeyError::Invalid("ssh fingerprint missing".to_owned()))?;
    Ok(fingerprint.to_owned())
}

fn validate_gpg(private_key: &str) -> Result<String, KeyError> {
    let dir = TempDir::new()?;
    let home = dir.path.join("gnupg");
    ensure_private_dir(&home)?;
    let key_file = dir.path.join("key.asc");
    write_private(&key_file, private_key)?;
    let imported = Command::new("gpg")
        .arg("--homedir")
        .arg(&home)
        .args(["--batch", "--no-tty", "--import"])
        .arg(&key_file)
        .output()
        .map_err(|err| KeyError::Invalid(format!("gpg: {err}")))?;
    if !imported.status.success() {
        return Err(KeyError::Invalid(format!(
            "gpg key rejected: {}",
            String::from_utf8_lossy(&imported.stderr).trim()
        )));
    }
    let listed = Command::new("gpg")
        .arg("--homedir")
        .arg(&home)
        .args(["--batch", "--no-tty", "--with-colons", "--list-secret-keys"])
        .output()
        .map_err(|err| KeyError::Invalid(format!("gpg: {err}")))?;
    if !listed.status.success() {
        return Err(KeyError::Invalid(format!(
            "gpg key rejected: {}",
            String::from_utf8_lossy(&listed.stderr).trim()
        )));
    }
    let listed = String::from_utf8_lossy(&listed.stdout);
    let fingerprint = signing_fingerprint(&listed)
        .ok_or_else(|| KeyError::Invalid("gpg key has no secret signing key".to_owned()))?;
    // prove the key signs without a pinentry: a passphrase-protected key cannot be used
    // headlessly by the daemon.
    let clear = dir.path.join("clear");
    write_private(&clear, "")?;
    let signature = dir.path.join("sig");
    let signed = Command::new("gpg")
        .arg("--homedir")
        .arg(&home)
        .args([
            "--batch",
            "--no-tty",
            "--pinentry-mode",
            "loopback",
            "--passphrase",
            "",
            "--local-user",
            &fingerprint,
            "--detach-sign",
            "--output",
        ])
        .arg(&signature)
        .arg(&clear)
        .output()
        .map_err(|err| KeyError::Invalid(format!("gpg: {err}")))?;
    if !signed.status.success() {
        return Err(KeyError::Invalid(format!(
            "gpg key must not have a passphrase: {}",
            String::from_utf8_lossy(&signed.stderr).trim()
        )));
    }
    Ok(fingerprint)
}

fn signing_fingerprint(listing: &str) -> Option<String> {
    let mut expect_fingerprint = false;
    for line in listing.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        match fields.first().copied() {
            Some("sec" | "ssb") => {
                let caps = fields.get(11).copied().unwrap_or_default();
                expect_fingerprint = caps.contains('s') || caps.contains('S');
            }
            Some("fpr") if expect_fingerprint => {
                return fields.get(9).map(|value| (*value).to_owned());
            }
            Some("fpr") => expect_fingerprint = false,
            _ => {}
        }
    }
    None
}

fn ensure_private_dir(dir: &Path) -> Result<(), KeyError> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private(path: &Path, body: &str) -> Result<(), KeyError> {
    std::fs::write(path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Result<Self, KeyError> {
        let path = std::env::temp_dir().join(format!("sa-keys-{}", uuid::Uuid::new_v4()));
        ensure_private_dir(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.path));
    }
}
