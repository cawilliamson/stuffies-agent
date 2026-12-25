//! workspace locking and the unattended checkpoint.
//!
//! the checkpoint is the one guard a turn has: the user's defence against a bad turn is that
//! their directory is exactly as they left it, plus the edits they wanted. a turn leaves no
//! trace in the directory it works on — everything the agent writes for its own bookkeeping
//! lives under `$XDG_STATE_HOME/stuffies-agent` and `$XDG_RUNTIME_DIR`.
//!
//! why a shadow store and not the workspace's `.git`: a ref and its objects there are a trace
//! in the user's repository — they survive pruning until a `git gc`, grow the object store on
//! every detached turn, and make `git fsck` and `git log --all` say things about `sa`. a
//! shadow store is one directory, removed with `rm -rf`.
//!
//! why not `git stash`: `push` cleans the worktree, which is the opposite of what a checkpoint
//! wants, and mutates a shared list; `create` avoids the list but silently ignores untracked
//! files, which is exactly what an agent writes. a commit over a tree built from the worktree
//! captures tracked and untracked files, changes nothing in place, and is removed by deleting
//! a ref.
//!
//! retention: ten per session, pruned automatically, and anything older than seven days
//! deleted with its objects. a checkpoint nothing will restore is a leak.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gix_hash::{Kind as HashKind, ObjectId};
use gix_object::tree::{Entry, EntryKind, EntryMode};
use gix_object::{Commit, Kind, TreeRefIter};
use gix_ref::file::ReferenceExt as _;
use gix_ref::file::Store as RefStore;
use gix_ref::transaction::{PreviousValue, RefEdit};
use gix_ref::{store::WriteReflog, Target};
use serde_json::{json, Value};

use crate::odb::Loose;

/// the store never leaves the machine it was written on, so the hash kind is fixed.
const HASH: HashKind = HashKind::Sha1;

/// how long a reference edit waits for another process's lock. a checkpoint is written once
/// per turn, so the only contender is a second session in the same repository.
const REF_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// the config root. everything sa reads about a workspace lives here, never in the
/// workspace itself.
#[must_use]
pub fn config_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map_or_else(
            || PathBuf::from(".config"),
            |dirs| dirs.config_dir().to_path_buf(),
        )
        .join("stuffies-agent")
}

fn home() -> PathBuf {
    directories::BaseDirs::new()
        .map_or_else(|| PathBuf::from("."), |dirs| dirs.home_dir().to_path_buf())
}

/// a stable directory name for a workspace path.
///
/// matches the scheme pi-contexts uses for `~/.pi/agent/projects/`, so one dotfiles module
/// can deploy context for both agents from the same source tree.
#[must_use]
pub fn slug(path: &Path) -> String {
    let raw = path.display().to_string();
    raw.trim_start_matches('/').replace('/', "-")
}

/// per-workspace config directory, keyed by the workspace path.
#[must_use]
pub fn workspace_config_dir(workspace: &Path) -> PathBuf {
    config_dir().join("workspaces").join(slug(workspace))
}

/// the context files pi-contexts deploys, in injection order.
pub const CONTEXT_FILES: [&str; 4] = [
    "PERSONALITY.md",
    "AGENTS.md",
    "RULES.md",
    "APPEND_SYSTEM.md",
];

/// one context file discovered on disk.
#[derive(Debug, Clone)]
pub struct ContextFile {
    /// the file's name, e.g. `AGENTS.md`.
    pub name: String,
    /// where the file was found.
    pub path: PathBuf,
    /// the file's text.
    pub body: String,
}

/// the directories context applies to, outermost first.
///
/// every ancestor from home down to the workspace itself: a file in a parent directory
/// applies to everything beneath it, the way pi-contexts layers a home context over a
/// project one.
#[must_use]
pub fn context_scopes(workspace: &Path) -> Vec<PathBuf> {
    context_scopes_in(workspace, &home())
}

/// the same, against an explicit home. keeps tests free of process-global environment.
#[must_use]
pub fn context_scopes_in(workspace: &Path, home: &Path) -> Vec<PathBuf> {
    let workspace = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let mut chain: Vec<PathBuf> = workspace.ancestors().map(Path::to_path_buf).collect();
    chain.reverse();
    // a file above home belongs to the machine, not to this operator, so the chain starts
    // at home when the workspace is inside it.
    chain
        .iter()
        .position(|step| *step == home)
        .map_or_else(|| vec![workspace], |at| chain.split_off(at))
}

/// the roots one scope is read from, highest precedence first: the deployed config for that
/// directory, then the directory itself, where a repository may already carry its own.
#[must_use]
pub fn scope_roots(scope: &Path) -> Vec<PathBuf> {
    vec![workspace_config_dir(scope), scope.to_path_buf()]
}

/// the roots context is read from, highest precedence first, for every scope in order.
///
/// nothing here is ever written to: the deployed config dir belongs to the operator, and
/// the workspace and daemon directories are read-only as far as `sa` is concerned.
#[must_use]
pub fn context_roots(workspace: &Path, cwd: Option<&Path>) -> Vec<PathBuf> {
    scopes_with(workspace, cwd)
        .iter()
        .flat_map(|scope| scope_roots(scope))
        .collect()
}

/// the scopes that apply, with the client's own directory appended when it is elsewhere.
#[must_use]
fn scopes_with(workspace: &Path, cwd: Option<&Path>) -> Vec<PathBuf> {
    scopes_with_in(workspace, cwd, &home())
}

fn scopes_with_in(workspace: &Path, cwd: Option<&Path>, home: &Path) -> Vec<PathBuf> {
    let mut scopes = context_scopes_in(workspace, home);
    if let Some(cwd) = cwd {
        if cwd != workspace {
            scopes.extend(context_scopes_in(cwd, home));
        }
    }
    scopes.dedup();
    scopes
}

/// every context file that applies to a workspace, outermost scope first, so a parent's
/// context is followed by the child's rather than replaced by it.
#[must_use]
pub fn context_files(workspace: &Path, cwd: Option<&Path>) -> Vec<ContextFile> {
    scopes_with(workspace, cwd)
        .iter()
        .flat_map(|scope| context_files_in(&scope_roots(scope)))
        .collect()
}

/// the same, against explicit roots. keeps tests free of process-global environment.
#[must_use]
pub fn context_files_in(roots: &[PathBuf]) -> Vec<ContextFile> {
    // within one scope this is precedence: the first root that provides a file wins, so a
    // deployed copy is used instead of the repository's rather than both.
    let mut out = Vec::new();
    for name in CONTEXT_FILES {
        for root in roots {
            let path = root.join(name);
            // the logical path is what the operator is shown: a deployed file is a symlink
            // into the store, and the store path says nothing about where it came from.
            let Ok(canonical) = std::fs::canonicalize(&path) else {
                continue;
            };
            let Ok(body) = std::fs::read_to_string(&canonical) else {
                continue;
            };
            if body.trim().is_empty() {
                continue;
            }
            out.push(ContextFile {
                name: name.to_owned(),
                path,
                body,
            });
            break;
        }
    }
    out
}

/// one file in a context listing, with what it adds to the prompt.
#[derive(Debug, Clone)]
pub struct ContextListing {
    /// the path as the tree shows it.
    pub path: String,
    /// the path below the root that provided it, which is what the tree is drawn from.
    pub relative: String,
    /// the root that provided it, so a file deployed elsewhere is not shown inside a
    /// directory it does not live in.
    pub provider: String,
    /// how many tokens the file's body is estimated at.
    pub tokens: u64,
}

/// a root that provides context, and the files under it, sorted.
#[derive(Debug, Clone)]
pub struct ContextGroup {
    /// the root directory that provided the files.
    pub root: String,
    /// the files under it.
    pub files: Vec<ContextListing>,
}

/// a skill directory discovered on disk.
#[derive(Debug, Clone)]
pub struct SkillRef {
    /// the skill's name.
    pub name: String,
    /// the directory holding `SKILL.md`.
    pub path: PathBuf,
    /// the one-line summary from the skill's frontmatter.
    pub summary: String,
}

/// the context a directory provides, grouped by the directory it applies to.
///
/// this is the shape the operator is shown at the start of a session. every scope
/// contributes, so a parent's context is listed alongside the workspace's.
#[must_use]
pub fn context_listing(workspace: &Path, cwd: Option<&Path>) -> Vec<ContextGroup> {
    context_listing_in(workspace, cwd, &home())
}

/// the same, against an explicit home. keeps tests free of process-global environment.
#[must_use]
pub fn context_listing_in(workspace: &Path, cwd: Option<&Path>, home: &Path) -> Vec<ContextGroup> {
    let mut groups = Vec::new();
    for scope in scopes_with_in(workspace, cwd, home) {
        let roots = scope_roots(&scope);
        let mut files: Vec<ContextListing> = Vec::new();
        for file in context_files_in(&roots) {
            files.push(ContextListing {
                relative: relative_to(&roots, &file.path),
                provider: provider_of(&roots, &file.path),
                path: file.path.display().to_string(),
                tokens: crate::tokens::estimate_rounded(&file.body),
            });
        }
        for skill in skills_in(&roots) {
            let body = std::fs::read_to_string(&skill.path).unwrap_or_default();
            files.push(ContextListing {
                relative: relative_to(&roots, &skill.path),
                provider: provider_of(&roots, &skill.path),
                path: skill.path.display().to_string(),
                tokens: crate::tokens::estimate_rounded(&body),
            });
        }
        if files.is_empty() {
            continue;
        }
        files.sort_by(|left, right| left.path.cmp(&right.path));
        files.dedup_by(|left, right| left.path == right.path);
        groups.push(ContextGroup {
            root: scope.display().to_string(),
            files,
        });
    }
    groups.sort_by(|left, right| left.root.cmp(&right.root));
    groups
}

/// the path of a file below the root that provided it. a file outside every root keeps its
/// own name, so it is never given a directory it does not live in.
#[must_use]
fn relative_to(roots: &[PathBuf], path: &Path) -> String {
    roots
        .iter()
        .find_map(|root| path.strip_prefix(root).ok())
        .map_or_else(
            || {
                path.file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
            },
            |rest| rest.display().to_string(),
        )
}

/// the root a file was found under, as a path.
#[must_use]
fn provider_of(roots: &[PathBuf], path: &Path) -> String {
    roots
        .iter()
        .find(|root| path.starts_with(root))
        .map_or_else(String::new, |root| root.display().to_string())
}

/// a one-line summary for a skill file, from its frontmatter or first heading.
fn skill_summary(body: &str) -> String {
    for line in body.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("description:") {
            return rest.trim().trim_matches('"').to_owned();
        }
    }
    body.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with("---") && !line.starts_with('#'))
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect()
}

/// skill directories that apply to a workspace, in the same precedence order.
#[must_use]
pub fn skills(workspace: &Path, cwd: Option<&Path>) -> Vec<SkillRef> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for scope in scopes_with(workspace, cwd) {
        for skill in skills_in(&scope_roots(&scope)) {
            if seen.insert(skill.name.clone()) {
                out.push(skill);
            }
        }
    }
    out
}

/// the same, against explicit roots.
#[must_use]
pub fn skills_in(roots: &[PathBuf]) -> Vec<SkillRef> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for root in roots {
        let dir = root.join("skills");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<_> = entries.filter_map(Result::ok).collect();
        names.sort_by_key(std::fs::DirEntry::file_name);
        for entry in names {
            let file = entry.path().join("SKILL.md");
            let Ok(canonical) = std::fs::canonicalize(&file) else {
                continue;
            };
            // dedup follows the real file, so one skill linked twice is listed once; the
            // path recorded is the logical one the operator recognises.
            if !seen.insert(canonical.clone()) {
                continue;
            }
            let Ok(body) = std::fs::read_to_string(&canonical) else {
                continue;
            };
            out.push(SkillRef {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: file,
                summary: skill_summary(&body),
            });
        }
    }
    out
}

/// persona and project context for a workspace, assembled for the system prompt.
///
/// read only: files are read from the config dir, the workspace and the daemon's own
/// directory, and never created or modified.
#[must_use]
pub fn context(workspace: &Path, cwd: Option<&Path>) -> Option<String> {
    let mut parts: Vec<String> = context_files(workspace, cwd)
        .into_iter()
        .map(|file| file.body)
        .collect();

    let found = skills(workspace, cwd);
    if !found.is_empty() {
        let mut listing = String::from(
            "Skills available in this workspace. Read the file when the task matches it:\n",
        );
        for skill in found {
            let _ = writeln!(
                &mut listing,
                "- {} ({}): {}",
                skill.name,
                skill.path.display(),
                skill.summary
            );
        }
        parts.push(listing);
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

/// why a workspace operation failed.
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceError {
    /// the filesystem refused an operation.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// a git object could not be read or written.
    #[error("git: {0}")]
    Git(String),
    /// the directory is not inside a git repository.
    #[error("not a git repository: {0}")]
    NotARepository(String),
    /// no checkpoint matches the given id or prefix.
    #[error("no checkpoint matches {0}")]
    NoSuchCheckpoint(String),
    /// the given prefix matches more than one checkpoint.
    #[error("{0} matches more than one checkpoint; give more of the id")]
    AmbiguousCheckpoint(String),
}

/// an exclusive lock on a repository's git common directory, held against other processes.
///
/// waiting for it blocks the calling thread, so callers in a task take it through [`Gate`],
/// which queues in-process without a thread and only reaches the flock once it is next in line.
pub struct WorkspaceLock {
    _lock: nix::fcntl::Flock<File>,
}

/// the gate that keeps two writers out of one working tree, across tasks and across processes.
///
/// the flock underneath is what makes it hold between daemons; the async mutex in front of it
/// is what makes waiting free — a turn parked behind another turn's write costs no thread, and
/// the gate is held for one mutating tool call rather than for a whole turn, so two sessions in
/// one repository stream from the model at the same time.
pub struct Gate {
    lock_dir: PathBuf,
    /// one mutex per workspace identity, so waiters queue without holding a thread.
    queues: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// the workspace, held: released on drop.
pub struct GateGuard {
    _file: WorkspaceLock,
    _held: tokio::sync::OwnedMutexGuard<()>,
}

impl Gate {
    /// a gate whose lock files live in `lock_dir`.
    #[must_use]
    pub fn new(lock_dir: PathBuf) -> Self {
        Self {
            lock_dir,
            queues: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// the queue for one workspace, made on first use.
    fn queue(&self, name: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.queues
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(name.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    /// waits for the workspace and takes it.
    pub async fn acquire(&self, workspace: &Path) -> Result<GateGuard, WorkspaceError> {
        let name = identity(workspace);
        let held = self.queue(&name).lock_owned().await;
        let lock_dir = self.lock_dir.clone();
        // the flock blocks, so it waits on a thread of its own rather than on one of ours. one
        // thread per contended repository, not per waiting turn: the queue above has already
        // taken the rest.
        let file = tokio::task::spawn_blocking(move || lock_identity(&name, &lock_dir))
            .await
            .map_err(|err| WorkspaceError::Io(std::io::Error::other(err.to_string())))??;
        Ok(GateGuard {
            _file: file,
            _held: held,
        })
    }

    /// takes the workspace only if it is free, for a caller that cannot wait.
    pub fn try_acquire(&self, workspace: &Path) -> Result<Option<GateGuard>, WorkspaceError> {
        let name = identity(workspace);
        let Ok(held) = self.queue(&name).try_lock_owned() else {
            return Ok(None);
        };
        Ok(
            try_lock_identity(&name, &self.lock_dir)?.map(|file| GateGuard {
                _file: file,
                _held: held,
            }),
        )
    }
}

use std::io::Error;
use std::os::unix::fs::PermissionsExt as _;

/// writes `body` to `path`, atomically, keeping the mode the file already had.
///
/// the work is [`rig_tools::fs::write_atomic`]'s: a temporary beside the target, fsynced and
/// renamed, permissions kept, parents created and a symlink followed to what it names.
///
/// # Errors
///
/// Returns the io error from creating or writing the temporary, or from the rename. a failed
/// write leaves no temporary behind to look like source.
pub fn write(path: &Path, body: &[u8]) -> std::io::Result<()> {
    rig_tools::fs::write_atomic(path, body)
}

/// writes `body` to `path` and then sets its mode, for the callers whose mode comes from the
/// thing being restored rather than from the file that happens to be there now.
///
/// # Errors
///
/// The same as [`write()`], plus a failure to set the mode.
pub fn write_with_mode(path: &Path, body: &[u8], mode: u32) -> std::io::Result<()> {
    write(path, body)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(Error::other)
}

/// the git directory of the repository `workspace` belongs to.
///
/// asked of gix rather than worked out here: a `.git` directory, a `.git` file and a linked
/// worktree are three different layouts, and which one a directory is, is git's to say.
fn repository(workspace: &Path) -> Result<PathBuf, WorkspaceError> {
    let (path, _trust) = gix_discover::upwards(workspace)
        .map_err(|_| WorkspaceError::NotARepository(workspace.display().to_string()))?;
    let (git_dir, _worktree) = path.into_repository_and_work_tree_directories();
    Ok(git_dir)
}

/// the git common directory, which is shared by every worktree of one repository.
pub fn git_common_dir(workspace: &Path) -> Result<PathBuf, WorkspaceError> {
    let git_dir = repository(workspace)?;
    // a linked worktree keeps its own directory under the main repository's and names the
    // main one in `commondir`, so reading it is what makes every worktree of one repository
    // resolve to the same lock and the same store.
    Ok(
        gix_discover::path::from_plain_file_relative_to_file(&git_dir.join("commondir"))
            .and_then(Result::ok)
            .unwrap_or(git_dir),
    )
}

/// the reference store of a bare directory we own.
fn refs(store: &Path) -> RefStore {
    let mut refs = RefStore::at(store.to_path_buf(), HASH);
    // nothing reads a reflog here: the checkpoint refs are the record, and a reflog beside
    // them would be a second copy of the same fact.
    refs.write_reflog = WriteReflog::Disable;
    refs
}

/// a stable name for what a workspace is part of: its repository's common git directory when
/// it has one, its own path when it does not.
///
/// two things key on this — the lock a turn takes and the store its checkpoints go in — and
/// they have to agree: if they did not, two sessions in one repository would serialise against
/// different locks while writing into the same store.
fn identity(workspace: &Path) -> String {
    use sha2::{Digest, Sha256};

    let path = git_common_dir(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(path.display().to_string().as_bytes());
    let mut name = String::new();
    for byte in hasher.finalize() {
        let _ = write!(name, "{byte:02x}");
    }
    name
}

/// takes the workspace lock, creating the lock directory if needed.
pub fn lock(workspace: &Path, lock_dir: &Path) -> Result<WorkspaceLock, WorkspaceError> {
    lock_identity(&identity(workspace), lock_dir)
}

/// the same, keyed on an identity that is already known.
fn lock_identity(name: &str, lock_dir: &Path) -> Result<WorkspaceLock, WorkspaceError> {
    use nix::fcntl::{Flock, FlockArg};

    let file = lock_file(name, lock_dir)?;
    let lock = Flock::lock(file, FlockArg::LockExclusive)
        .map_err(|(_, err)| WorkspaceError::Io(std::io::Error::from_raw_os_error(err as i32)))?;
    Ok(WorkspaceLock { _lock: lock })
}

/// the same again, but only if the workspace is free.
fn try_lock_identity(name: &str, lock_dir: &Path) -> Result<Option<WorkspaceLock>, WorkspaceError> {
    use nix::fcntl::{Flock, FlockArg};

    let file = lock_file(name, lock_dir)?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(lock) => Ok(Some(WorkspaceLock { _lock: lock })),
        Err((_, nix::errno::Errno::EWOULDBLOCK)) => Ok(None),
        Err((_, err)) => Err(WorkspaceError::Io(std::io::Error::from_raw_os_error(
            err as i32,
        ))),
    }
}

/// the lock file for one workspace, created if it is not there yet.
fn lock_file(name: &str, lock_dir: &Path) -> Result<File, WorkspaceError> {
    std::fs::create_dir_all(lock_dir)?;
    Ok(File::create(lock_dir.join(format!("{name}.lock")))?)
}

/// a checkpoint commit built against a temporary index, so neither the worktree nor the real
/// index is touched.
pub struct Checkpoint {
    /// the commit's own id: what a user types to rewind to it.
    pub commit: String,
    /// the ref the commit is written under, under `refs/sa/checkpoints/`.
    pub reference: String,
    /// the workspace's HEAD when the checkpoint was made, if it had one.
    pub base_commit: Option<String>,
    /// the id of the tree the commit records.
    pub tree: String,
    /// the shadow git directory the commit lives in, which is never the workspace's `.git`.
    pub store: PathBuf,
}

/// how long a checkpoint is kept after the turn that made it. past this it is deleted, and
/// the objects behind it are pruned with it.
pub const CHECKPOINT_MAX_AGE: std::time::Duration = std::time::Duration::from_hours(7 * 24);

/// the identity a checkpoint is committed under: sa's own, so a user who sets `user.name` per
/// repository rather than globally still gets a checkpoint.
const SA_NAME: &str = "sa";
const SA_EMAIL: &str = "sa@localhost";

/// the directory a workspace's checkpoints live in: one bare git directory per repository,
/// named for the repository's common git directory so worktrees share it.
///
/// it is deliberately outside the workspace. the workspace's own `.git` is the user's, and a
/// turn must not add a ref or an object to it.
fn checkpoint_store(workspace: &Path, root: &Path) -> PathBuf {
    // the same identity the lock uses, so a repository's store and its lock cannot diverge.
    root.join(identity(workspace))
}

/// gix speaks in its own errors; the daemon speaks in one.
fn git_error(err: impl std::fmt::Display) -> WorkspaceError {
    WorkspaceError::Git(err.to_string())
}

/// the store, created as a bare repository on first use. the object format is git's, so what
/// the store holds is exactly what git reads back.
fn ensure_store(store: &Path) -> Result<Loose, WorkspaceError> {
    if Loose::is_initialised(store) {
        return Ok(Loose::at(store));
    }
    Loose::create(store)
}

/// where HEAD was, when there is one. recorded for the reader, not for the commit: the
/// checkpoint has no parent, so a workspace with no history can still be checkpointed.
fn head_commit(workspace: &Path) -> Option<String> {
    let refs = refs(&repository(workspace).ok()?);
    let head = refs.find("HEAD").ok()?;
    let id = match head.target {
        Target::Object(id) => id,
        // an unborn branch has a name and no commit yet, which is not a base to record.
        Target::Symbolic(_) => head
            .follow(&refs)?
            .ok()?
            .target
            .try_id()
            .map(ToOwned::to_owned)?,
    };
    Some(id.to_string())
}

/// the mode a worktree file is recorded with. bytes are stored as they are, and the
/// executable bit is recorded, because that is what a checkpoint is for.
fn file_mode(meta: &std::fs::Metadata) -> EntryMode {
    use std::os::unix::fs::PermissionsExt as _;

    if meta.file_type().is_symlink() {
        return EntryKind::Link.into();
    }
    if meta.permissions().mode() & 0o111 != 0 {
        return EntryKind::BlobExecutable.into();
    }
    EntryKind::Blob.into()
}

/// one tree, and every tree under it, from the paths a snapshot collected.
fn build_tree(
    store: &Loose,
    prefix: &[String],
    files: &[(Vec<String>, EntryMode, ObjectId)],
    dirs: &mut std::collections::BTreeSet<Vec<String>>,
) -> Result<Option<ObjectId>, WorkspaceError> {
    let mut entries: Vec<Entry> = Vec::new();
    let mut children: Vec<String> = Vec::new();

    for (components, mode, id) in files {
        if components.len() <= prefix.len() || !components.starts_with(prefix) {
            continue;
        }
        let rest = &components[prefix.len()..];
        if rest.len() == 1 {
            entries.push(Entry {
                mode: *mode,
                filename: rest[0].as_str().into(),
                oid: *id,
            });
        } else if !children.contains(&rest[0]) {
            children.push(rest[0].clone());
        }
    }

    for child in children {
        let mut next = prefix.to_vec();
        next.push(child.clone());
        dirs.insert(next.clone());
        if let Some(id) = build_tree(store, &next, files, dirs)? {
            entries.push(Entry {
                mode: EntryKind::Tree.into(),
                filename: child.as_str().into(),
                oid: id,
            });
        }
    }

    if entries.is_empty() {
        return Ok(None);
    }
    // git orders a tree's entries by name, with a directory sorting as if its name ended in
    // `/`. anything else and `git fsck` calls the tree unsorted. `Entry`'s ordering is that
    // rule, so the sort is the dependency's rather than a comparator kept here.
    entries.sort();
    let tree = gix_object::Tree { entries };
    Ok(Some(store.write(&tree)?))
}

/// writes the worktree into the store as a tree, and returns its id.
///
/// what is checkpointed is what the developer considers their source: the walk honours
/// `.gitignore` and the user's global excludes, and `.git` itself is never part of it. the
/// directory does not need to be a repository for this to work.
fn snapshot(store: &Loose, workspace: &Path) -> Result<ObjectId, WorkspaceError> {
    let walk = ignore::WalkBuilder::new(workspace)
        // a dotfile is source, not noise: `.github/workflows` is checkpointed.
        .hidden(false)
        // `.gitignore` applies to a directory that is not a repository too, which is what
        // makes an unversioned workspace still checkpoint its source and not its build.
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();

    let mut files = Vec::new();
    for entry in walk {
        let entry = entry.map_err(|err| WorkspaceError::Git(err.to_string()))?;
        if entry.file_type().is_none_or(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(workspace) else {
            continue;
        };
        let components: Vec<String> = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        let meta = std::fs::symlink_metadata(path)?;
        // a socket or a fifo is not source, and reading one is a different operation than
        // reading a file: git skips them, so a checkpoint holds what git would.
        if !meta.is_file() && !meta.file_type().is_symlink() {
            continue;
        }
        let mode = file_mode(&meta);
        let bytes = if meta.file_type().is_symlink() {
            use std::os::unix::ffi::OsStrExt as _;
            std::fs::read_link(path)?.as_os_str().as_bytes().to_vec()
        } else {
            std::fs::read(path)?
        };
        let id = store.write_blob(&bytes)?;
        files.push((components, mode, id));
    }

    let mut dirs = std::collections::BTreeSet::new();
    let root = build_tree(store, &[], &files, &mut dirs)?.unwrap_or_else(|| {
        // an empty worktree is still a tree.
        ObjectId::empty_tree(HASH)
    });
    Ok(root)
}

/// creates a checkpoint for an unattended turn.
///
/// the commit is written to a shadow store under `root`, never to the workspace's `.git`, and
/// it has no parent: a checkpoint is a tree to restore, not a history to walk. the first
/// checkpoint of a repository copies its source tree into the store; later ones add only what
/// changed, because the objects they reuse are already there.
pub fn checkpoint(
    workspace: &Path,
    root: &Path,
    session_id: &str,
    seq: u64,
) -> Result<Checkpoint, WorkspaceError> {
    let base_commit = head_commit(workspace);
    let store_dir = checkpoint_store(workspace, root);
    let store = ensure_store(&store_dir)?;
    let tree = snapshot(&store, workspace)?;

    let signature = gix_actor::Signature {
        name: SA_NAME.into(),
        email: SA_EMAIL.into(),
        time: gix_object::date::Time::now_local_or_utc(),
    };
    let commit = Commit {
        tree,
        parents: Vec::new().into(),
        author: signature.clone(),
        committer: signature,
        encoding: None,
        message: format!("sa checkpoint {session_id} {seq}\n").into(),
        extra_headers: Vec::new(),
    };
    let id = store.write(&commit)?;

    let reference = format!("refs/sa/checkpoints/{session_id}/{seq}");
    refs(&store_dir)
        .transaction()
        .prepare(
            [RefEdit::update(
                reference.as_str().try_into().map_err(git_error)?,
                id,
                PreviousValue::Any,
                "sa checkpoint",
            )],
            REF_LOCK_TIMEOUT.into(),
            REF_LOCK_TIMEOUT.into(),
        )
        .map_err(git_error)?
        .commit(None::<gix_actor::SignatureRef<'_>>)
        .map_err(git_error)?;

    Ok(Checkpoint {
        commit: id.to_string(),
        reference,
        base_commit,
        tree: tree.to_string(),
        store: store_dir,
    })
}

/// the moment a commit was made, in unix seconds.
fn commit_seconds(objects: &Loose, id: ObjectId) -> Option<u64> {
    let (kind, body) = objects.read(id).ok()??;
    if kind != Kind::Commit {
        return None;
    }
    let commit = gix_object::CommitRef::from_bytes(&body, HASH).ok()?;
    let who = commit.committer().ok()?;
    u64::try_from(who.time().ok()?.seconds).ok()
}

/// every checkpoint ref in a store under `prefix`, as its name, the commit it names and when
/// that commit was made.
fn checkpoint_refs(
    store: &Path,
    prefix: &str,
) -> Result<Vec<(String, String, u64)>, WorkspaceError> {
    if !store.join("HEAD").exists() {
        return Ok(Vec::new());
    }
    let objects = Loose::at(store);
    let refs = refs(store);
    let mut out = Vec::new();
    for reference in refs.iter().map_err(git_error)?.all().map_err(git_error)? {
        let reference = reference.map_err(git_error)?;
        let name = reference.name.as_bstr().to_string();
        // a store holds only our checkpoints, so the prefix is a filter over a handful of
        // entries rather than a traversal of the reference hierarchy.
        if !name.starts_with(prefix) {
            continue;
        }
        let Some(id) = reference.target.try_id() else {
            continue;
        };
        out.push((
            name,
            id.to_string(),
            commit_seconds(&objects, id.to_owned()).unwrap_or_default(),
        ));
    }
    Ok(out)
}

/// the seq a checkpoint ref names, when the ref is one of a session's.
fn seq_of(reference: &str) -> Option<u64> {
    reference.rsplit('/').next()?.parse().ok()
}

/// deletes a checkpoint ref.
fn delete_ref(store: &Path, name: &str) -> Result<(), WorkspaceError> {
    refs(store)
        .transaction()
        .prepare(
            [RefEdit::delete(
                name.try_into().map_err(git_error)?,
                PreviousValue::Any,
            )],
            REF_LOCK_TIMEOUT.into(),
            REF_LOCK_TIMEOUT.into(),
        )
        .map_err(git_error)?
        .commit(None::<gix_actor::SignatureRef<'_>>)
        .map_err(git_error)?;
    Ok(())
}

/// marks an object and everything it reaches.
fn mark_reachable(objects: &Loose, id: ObjectId, seen: &mut std::collections::HashSet<ObjectId>) {
    if !seen.insert(id) {
        return;
    }
    let Ok(Some((kind, body))) = objects.read(id) else {
        return;
    };
    match kind {
        Kind::Commit => {
            if let Ok(commit) = gix_object::CommitRef::from_bytes(&body, HASH) {
                mark_reachable(objects, commit.tree(), seen);
            }
        }
        Kind::Tree => {
            for entry in TreeRefIter::from_bytes(&body, HASH).flatten() {
                mark_reachable(objects, entry.oid.to_owned(), seen);
            }
        }
        _ => {}
    }
}

/// deletes the objects nothing points at any more.
///
/// the store is ours and is never packed, so an object is a loose file under `objects/`, and
/// one no ref reaches is a file nothing can name again. this is the store's own bookkeeping,
/// not a git feature being reproduced: nothing collects, and the store only ever holds what we
/// wrote into it.
fn collect(store: &Path) -> Result<(), WorkspaceError> {
    let objects = Loose::at(store);
    let mut reachable = std::collections::HashSet::new();
    for reference in refs(store)
        .iter()
        .map_err(git_error)?
        .all()
        .map_err(git_error)?
    {
        let reference = reference.map_err(git_error)?;
        if let Some(id) = reference.target.try_id() {
            mark_reachable(&objects, id.to_owned(), &mut reachable);
        }
    }

    let objects_dir = store.join("objects");
    let Ok(dirs) = std::fs::read_dir(&objects_dir) else {
        return Ok(());
    };
    for dir in dirs.flatten() {
        let path = dir.path();
        if !path.is_dir() || path.ends_with("info") || path.ends_with("pack") {
            continue;
        }
        let Some(prefix) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(files) = std::fs::read_dir(&path) else {
            continue;
        };
        let mut left = 0;
        for file in files.flatten() {
            let Some(rest) = file.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let keep = ObjectId::from_hex(format!("{prefix}{rest}").as_bytes())
                .is_ok_and(|id| reachable.contains(&id));
            if keep {
                left += 1;
            } else {
                let _ = std::fs::remove_file(file.path());
            }
        }
        if left == 0 {
            let _ = std::fs::remove_dir(&path);
        }
    }
    Ok(())
}

/// keeps only the `keep` most recent checkpoint refs for a session.
pub fn prune_checkpoints(
    workspace: &Path,
    root: &Path,
    session_id: &str,
    keep: usize,
) -> Result<(), WorkspaceError> {
    let store = checkpoint_store(workspace, root);
    let prefix = format!("refs/sa/checkpoints/{session_id}/");
    let mut refs = checkpoint_refs(&store, &prefix)?;
    if refs.len() <= keep {
        return Ok(());
    }
    // the seq is a number, so it is ordered as one: a lexicographic sort puts `/10` before
    // `/9` and prunes the newest checkpoint instead of the oldest.
    refs.sort_by_key(|(name, _, _)| seq_of(name).unwrap_or_default());
    for (name, _, _) in &refs[..refs.len() - keep] {
        delete_ref(&store, name)?;
    }
    // the refs are gone but the objects behind them are not. the store is shared by every
    // session in the workspace, so collecting now is what makes a pruned checkpoint stop
    // costing disk; nothing else ever reaches those commits again.
    collect(&store)?;
    Ok(())
}

/// deletes every checkpoint older than `max_age`, and the store of a repository that has no
/// checkpoints left. a checkpoint nothing will restore is a leak, not a safety net.
///
/// returns the number of checkpoints removed. a store that cannot be read is skipped: one
/// stale directory must not stop a daemon from starting.
#[must_use]
pub fn expire_checkpoints(root: &Path, max_age: std::time::Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let cutoff = std::time::SystemTime::now()
        .checked_sub(max_age)
        .and_then(|when| when.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_secs());

    let mut removed = 0;
    for entry in entries.flatten() {
        let store = entry.path();
        if !store.is_dir() {
            continue;
        }
        let Ok(refs) = checkpoint_refs(&store, "refs/sa/checkpoints/") else {
            continue;
        };
        for (name, _, _) in refs.iter().filter(|(_, _, at)| *at < cutoff) {
            if delete_ref(&store, name).is_ok() {
                removed += 1;
            }
        }
        // nothing points at the objects any more. a store is a plain directory, so removing
        // it is the prune: an empty one is deleted outright, and one with checkpoints left
        // keeps the objects they still share.
        let empty =
            checkpoint_refs(&store, "refs/sa/checkpoints/").is_ok_and(|refs| refs.is_empty());
        if empty {
            let _ = std::fs::remove_dir_all(&store);
        } else {
            let _ = collect(&store);
        }
    }
    removed
}

/// one checkpoint a user can rewind to.
#[derive(Debug, Clone)]
pub struct CheckpointEntry {
    /// the commit id, which is what a user types.
    pub id: String,
    /// the session the checkpoint belongs to.
    pub session_id: String,
    /// the sequence number within the session.
    pub seq: u64,
    /// unix seconds the checkpoint was made.
    pub at: u64,
}

/// every checkpoint of a workspace, newest first.
pub fn list_checkpoints(
    workspace: &Path,
    root: &Path,
) -> Result<Vec<CheckpointEntry>, WorkspaceError> {
    let store = checkpoint_store(workspace, root);
    let mut out = Vec::new();
    for (name, id, at) in checkpoint_refs(&store, "refs/sa/checkpoints/")? {
        let Some(tail) = name.strip_prefix("refs/sa/checkpoints/") else {
            continue;
        };
        let Some((session_id, _seq)) = tail.rsplit_once('/') else {
            continue;
        };
        out.push(CheckpointEntry {
            id,
            session_id: session_id.to_owned(),
            // the same reader the pruner uses: two parses of one reference name is two
            // answers to how a seq is spelled.
            seq: seq_of(&name).unwrap_or_default(),
            at,
        });
    }
    out.sort_by(|a, b| b.at.cmp(&a.at).then(b.seq.cmp(&a.seq)));
    Ok(out)
}

/// restores one tree, and every tree under it, over the working tree.
fn restore_tree(
    objects: &Loose,
    id: ObjectId,
    dir: &Path,
    files: &mut usize,
) -> Result<(), WorkspaceError> {
    let (kind, body) = objects
        .read(id)?
        .ok_or_else(|| WorkspaceError::Git(format!("missing tree {id}")))?;
    if kind != Kind::Tree {
        return Err(WorkspaceError::Git(format!("{id} is not a tree")));
    }

    for entry in TreeRefIter::from_bytes(&body, HASH) {
        let entry = entry.map_err(git_error)?;
        let path = dir.join(entry.filename.to_string());
        match entry.mode.kind() {
            EntryKind::Tree => {
                restore_tree(objects, entry.oid.to_owned(), &path, files)?;
            }
            EntryKind::Blob | EntryKind::BlobExecutable => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let Some((_, blob)) = objects.read(entry.oid.to_owned())? else {
                    return Err(WorkspaceError::Git(format!("missing blob {}", entry.oid)));
                };
                // the checkpoint's own mode, both ways round: a file that was executable comes
                // back executable, and one that was not stops being executable. preserving
                // whatever happened to be on disk did the first and never the second.
                let mode = if matches!(entry.mode.kind(), EntryKind::BlobExecutable) {
                    0o755
                } else {
                    0o644
                };
                // atomically, so a crash part way through a rewind leaves whole files rather
                // than one that is neither version.
                write_with_mode(&path, &blob, mode)?;
                *files += 1;
            }
            EntryKind::Link => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let Some((_, blob)) = objects.read(entry.oid.to_owned())? else {
                    return Err(WorkspaceError::Git(format!("missing blob {}", entry.oid)));
                };
                let target = std::str::from_utf8(&blob)
                    .map_err(|err| WorkspaceError::Git(err.to_string()))?;
                let _ = std::fs::remove_file(&path);
                std::os::unix::fs::symlink(target, &path)?;
                *files += 1;
            }
            EntryKind::Commit => {}
        }
    }
    Ok(())
}

/// restores the workspace to a checkpoint, given its commit id or a unique prefix of it.
///
/// files the checkpoint holds are written back over the working tree. files created after it
/// are left alone: a rewind restores what was there, it does not delete what was added, and
/// saying so is better than silently removing a file the operator made by hand.
///
/// returns how many files the checkpoint holds.
pub fn rewind(workspace: &Path, root: &Path, id: &str) -> Result<usize, WorkspaceError> {
    let store = checkpoint_store(workspace, root);
    let all = list_checkpoints(workspace, root)?;
    let matches: Vec<&CheckpointEntry> = all
        .iter()
        .filter(|entry| entry.id.starts_with(id))
        .collect();
    let entry = match matches.as_slice() {
        [] => return Err(WorkspaceError::NoSuchCheckpoint(id.to_owned())),
        [one] => *one,
        _ => return Err(WorkspaceError::AmbiguousCheckpoint(id.to_owned())),
    };
    let objects = Loose::at(&store);
    let id = entry.id.parse::<ObjectId>().map_err(git_error)?;
    let (kind, body) = objects
        .read(id)?
        .ok_or_else(|| WorkspaceError::NoSuchCheckpoint(entry.id.clone()))?;
    if kind != Kind::Commit {
        return Err(WorkspaceError::Git(format!("{id} is not a commit")));
    }
    let commit = gix_object::CommitRef::from_bytes(&body, HASH).map_err(git_error)?;
    let mut files = 0;
    restore_tree(&objects, commit.tree(), workspace, &mut files)?;
    Ok(files)
}

/// the event payload a `checkpoint` event carries.
#[must_use]
pub fn checkpoint_payload(checkpoint: &Checkpoint) -> Value {
    let mut payload = json!({
        "id": checkpoint.commit,
        "ref": checkpoint.reference,
        "tree": checkpoint.tree,
        "store": checkpoint.store.display().to_string(),
        "includes_untracked": true,
    });
    if let Some(base) = &checkpoint.base_commit {
        payload["base_commit"] = json!(base);
    }
    payload
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .expect("git");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "test"]);
        std::fs::write(dir.path().join("a.txt"), "one").expect("write");
        run(&["add", "-A"]);
        run(&["commit", "-qm", "init"]);
        dir
    }

    /// runs git, for the tests: the store is a git repository, so the binary is the reader
    /// that proves what sa wrote is what git reads.
    fn git(dir: &std::path::Path, args: &[&str]) -> Result<String, WorkspaceError> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(WorkspaceError::Git(format!(
                "git {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// the refs of a session's checkpoints, read from the shadow store rather than the repo.
    fn store_refs(dir: &std::path::Path, root: &std::path::Path, session: &str) -> String {
        let store = checkpoint_store(dir, root);
        std::process::Command::new("git")
            .env("GIT_DIR", &store)
            .args([
                "for-each-ref",
                "--format=%(refname)",
                &format!("refs/sa/checkpoints/{session}/"),
            ])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_default()
    }

    #[test]
    fn checkpoint_captures_untracked_files_without_touching_the_worktree() {
        let dir = repo();
        let root = tempfile::tempdir().expect("root");
        std::fs::write(dir.path().join("new.txt"), "untracked").expect("write");

        let checkpoint = checkpoint(dir.path(), root.path(), "s1", 1).expect("checkpoint");

        assert!(
            dir.path().join("new.txt").exists(),
            "the worktree must be untouched"
        );
        assert_ne!(checkpoint.tree, "");

        // the index must still be clean: `git add -A` went to the temporary index only.
        let staged = git(dir.path(), &["diff", "--cached", "--name-only"]).expect("diff");
        assert!(staged.is_empty(), "real index was modified: {staged}");
    }

    /// the whole point of the shadow store: a checkpoint must not add a ref or an object to
    /// the user's `.git`.
    ///
    /// the assertion is about the object itself, not the shape of `.git/objects`: git runs
    /// `gc --auto` in the background after a commit, so counting entries there is a race.
    #[test]
    fn checkpoint_writes_nothing_into_the_workspace_git_dir() {
        let dir = repo();
        let root = tempfile::tempdir().expect("root");

        let checkpoint = checkpoint(dir.path(), root.path(), "s1", 1).expect("checkpoint");

        assert!(
            git(dir.path(), &["for-each-ref", "refs/sa/"])
                .expect("refs")
                .is_empty(),
            "no checkpoint ref may be written into the workspace's .git"
        );
        assert!(
            git(dir.path(), &["cat-file", "-e", &checkpoint.commit]).is_err(),
            "the checkpoint object must not be in the workspace's .git"
        );
        assert_eq!(
            store_refs(dir.path(), root.path(), "s1").lines().count(),
            1,
            "the checkpoint belongs in the shadow store"
        );
    }

    /// a checkpoint nothing will restore is a leak. past its age it goes, and so does the
    /// store once nothing is left in it.
    #[test]
    fn old_checkpoints_expire_and_take_their_store_with_them() {
        let dir = repo();
        let root = tempfile::tempdir().expect("root");
        let checkpoint = checkpoint(dir.path(), root.path(), "s1", 1).expect("checkpoint");

        // rewrite the commit with a committer date in the past: the age is the commit's,
        // not the file's, so this is what a checkpoint from last month looks like.
        let store = &checkpoint.store;
        let old = std::process::Command::new("git")
            .env("GIT_DIR", store)
            .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00+0000")
            .args([
                "-c",
                "user.name=sa",
                "-c",
                "user.email=sa@localhost",
                "commit-tree",
                &checkpoint.tree,
                "-m",
                "sa checkpoint s1 1",
            ])
            .output()
            .expect("commit-tree");
        let old_commit = String::from_utf8_lossy(&old.stdout).trim().to_owned();
        std::process::Command::new("git")
            .env("GIT_DIR", store)
            .args(["update-ref", &checkpoint.reference, &old_commit])
            .output()
            .expect("update-ref");

        let removed = expire_checkpoints(root.path(), std::time::Duration::from_secs(3600));
        assert_eq!(removed, 1, "the aged checkpoint must go");
        assert!(
            !store.exists(),
            "a store with no checkpoints left must be removed"
        );
    }

    #[test]
    fn a_recent_checkpoint_is_not_expired() {
        let dir = repo();
        let root = tempfile::tempdir().expect("root");
        checkpoint(dir.path(), root.path(), "s1", 1).expect("checkpoint");

        let removed = expire_checkpoints(root.path(), CHECKPOINT_MAX_AGE);
        assert_eq!(removed, 0, "a fresh checkpoint must be kept");
        assert_eq!(
            store_refs(dir.path(), root.path(), "s1").lines().count(),
            1,
            "and it must still be restorable"
        );
    }

    #[test]
    fn checkpoint_ref_survives_and_prunes() {
        let dir = repo();
        let root = tempfile::tempdir().expect("root");
        for seq in 1..=3 {
            checkpoint(dir.path(), root.path(), "s1", seq).expect("checkpoint");
        }
        prune_checkpoints(dir.path(), root.path(), "s1", 2).expect("prune");
        let refs = store_refs(dir.path(), root.path(), "s1");
        assert_eq!(refs.lines().count(), 2, "{refs}");
    }

    #[test]
    fn pruning_keeps_the_newest_checkpoints_past_ten() {
        // the regression: the refs were sorted as text, so `/10` sorted before `/9` and the
        // newest checkpoint was the first thing pruned.
        let dir = repo();
        let root = tempfile::tempdir().expect("root");
        for seq in 1..=11 {
            checkpoint(dir.path(), root.path(), "s1", seq).expect("checkpoint");
        }
        prune_checkpoints(dir.path(), root.path(), "s1", 3).expect("prune");
        let refs = store_refs(dir.path(), root.path(), "s1");
        let mut kept: Vec<&str> = refs.lines().collect();
        kept.sort_unstable();
        assert_eq!(
            kept,
            [
                "refs/sa/checkpoints/s1/10",
                "refs/sa/checkpoints/s1/11",
                "refs/sa/checkpoints/s1/9"
            ],
            "the three most recent checkpoints survive"
        );
    }

    /// the worktree's own semantics decide what is stored. this machine's system git config
    /// sets `core.symlinks=false`, so a checkpoint that inherited it would record a link as a
    /// file and restore it as one.
    #[test]
    fn a_symlink_is_checkpointed_and_restored_as_a_symlink() {
        let dir = repo();
        let root = tempfile::tempdir().expect("root");
        std::os::unix::fs::symlink("a.txt", dir.path().join("link")).expect("symlink");

        let checkpoint = checkpoint(dir.path(), root.path(), "s1", 1).expect("checkpoint");
        std::fs::remove_file(dir.path().join("link")).expect("remove");
        rewind(dir.path(), root.path(), &checkpoint.commit).expect("rewind");

        let target = std::fs::read_link(dir.path().join("link")).expect("a link, not a file");
        assert_eq!(target, PathBuf::from("a.txt"));
    }

    #[test]
    fn lock_is_exclusive_per_repository() {
        let dir = repo();
        let locks = tempfile::tempdir().expect("locks");
        let first = lock(dir.path(), locks.path()).expect("first lock");

        // a second holder waits rather than sharing the workspace. flock blocks, so the
        // waiter is a thread and the proof is that it has not got in while the first is held.
        let (tx, rx) = std::sync::mpsc::channel();
        let path = dir.path().to_path_buf();
        let lock_dir = locks.path().to_path_buf();
        let waiter = std::thread::spawn(move || {
            let _second = lock(&path, &lock_dir).expect("second lock");
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(150))
                .is_err(),
            "a second lock was taken while the first was held"
        );
        drop(first);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("the waiter took the lock once it was freed");
        waiter.join().expect("join");
    }

    /// a directory that is not a repository is a perfectly good place to work. the store is
    /// ours, so a checkpoint does not need git to exist in the workspace at all.
    #[test]
    fn a_directory_that_is_not_a_repository_can_be_checkpointed() {
        let dir = tempfile::tempdir().expect("plain dir");
        let root = tempfile::tempdir().expect("root");
        std::fs::write(dir.path().join("a.txt"), "one").expect("write");

        let checkpoint =
            checkpoint(dir.path(), root.path(), "s1", 1).expect("a plain directory checkpoints");
        assert_eq!(checkpoint.base_commit, None, "there is no HEAD to record");

        let listed = list_checkpoints(dir.path(), root.path()).expect("list");
        assert_eq!(listed.len(), 1, "the checkpoint is listed");
        assert_eq!(listed[0].id, checkpoint.commit);
    }

    /// a plain directory is locked by its own path, so two sessions there still serialise
    /// and two different directories do not exclude one another.
    #[test]
    fn a_directory_that_is_not_a_repository_can_be_locked() {
        let one = tempfile::tempdir().expect("plain dir");
        let two = tempfile::tempdir().expect("another plain dir");
        let locks = tempfile::tempdir().expect("locks");
        let first = lock(one.path(), locks.path()).expect("a plain directory locks");
        let (tx, rx) = std::sync::mpsc::channel();
        let path = two.path().to_path_buf();
        let lock_dir = locks.path().to_path_buf();
        let other = std::thread::spawn(move || {
            let _second = lock(&path, &lock_dir).expect("the other directory locks");
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("two plain directories must not exclude one another");
        other.join().expect("join");
        drop(first);
    }

    #[test]
    fn rewind_restores_the_checkpointed_files() {
        let dir = repo();
        let root = tempfile::tempdir().expect("root");
        std::fs::write(dir.path().join("a.txt"), "before").expect("write");
        let checkpoint = checkpoint(dir.path(), root.path(), "s1", 1).expect("checkpoint");

        std::fs::write(dir.path().join("a.txt"), "after").expect("write");
        let restored = rewind(dir.path(), root.path(), &checkpoint.commit).expect("rewind");

        assert_eq!(
            restored, 1,
            "the checkpoint holds the one file the repo has"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).expect("read"),
            "before",
            "the checkpoint's content is back"
        );
    }

    #[test]
    fn rewind_accepts_a_unique_prefix_and_refuses_a_missing_id() {
        let dir = repo();
        let root = tempfile::tempdir().expect("root");
        let checkpoint = checkpoint(dir.path(), root.path(), "s1", 1).expect("checkpoint");
        let prefix = &checkpoint.commit[..8];

        rewind(dir.path(), root.path(), prefix).expect("a unique prefix rewinds");

        let missing = rewind(dir.path(), root.path(), "deadbeef");
        assert!(
            matches!(missing, Err(WorkspaceError::NoSuchCheckpoint(_))),
            "an unknown id is named, not guessed"
        );
    }

    #[test]
    fn a_write_replaces_the_file_and_keeps_its_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("run.sh");
        std::fs::write(&path, "one").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        write(&path, b"two").expect("atomic write");

        assert_eq!(std::fs::read_to_string(&path).expect("read"), "two");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "the executable bit survived");
    }

    #[test]
    fn a_write_leaves_no_temporary_behind() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file");
        write(&path, b"body").expect("write");

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["file"], "nothing else is left in the directory");
    }

    /// a checkpoint whose entry is not executable must come back not executable: preserving
    /// whatever mode happened to be on disk did the first half and never the second.
    #[test]
    fn a_restored_mode_can_clear_an_executable_bit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("file");
        std::fs::write(&path, "one").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        write_with_mode(&path, b"two", 0o644).expect("write with mode");

        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "the exec bit is gone");
    }

    #[test]
    fn slug_matches_the_pi_contexts_scheme() {
        // a table, because two hand-written assertions of one shape is the shape waiting to be
        // copied a third time.
        let cases = [
            ("/home/chrisaw/.dotfiles", "home-chrisaw-.dotfiles"),
            (
                "/home/chrisaw/Projects/treble_restlessos",
                "home-chrisaw-Projects-treble_restlessos",
            ),
        ];
        for (path, expected) in cases {
            assert_eq!(slug(Path::new(path)), expected, "{path}");
        }
    }

    #[test]
    fn a_non_repository_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(matches!(
            git_common_dir(dir.path()),
            Err(WorkspaceError::NotARepository(_))
        ));
    }
}
