//! project directory transfer over a self-contained archive format.
//!
//! It preserves file modes, symlinks, empty directories and `.git`, skips everything
//! gitignored (respecting nested `.gitignore` files, negation rules and git's exclude files),
//! and swaps atomically into a project path.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// how much archive data one read chunk carries when streamed over rpc.
pub const CHUNK_BYTES: usize = 512 * 1024;

/// why a transfer failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransferError {
    /// the filesystem refused an operation.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// the archive was malformed or contained an unsafe entry.
    #[error("archive: {0}")]
    Archive(String),
    /// the project path was invalid.
    #[error("project: {0}")]
    Project(#[from] crate::project::ProjectError),
}

/// how much of a transfer has completed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Progress {
    /// bytes written or extracted so far.
    pub bytes_done: u64,
    /// total bytes in the archive.
    pub bytes_total: u64,
    /// entries completed so far.
    pub entries_done: u64,
    /// total entries in the archive.
    pub entries_total: u64,
}

/// one file, directory or symlink in a project manifest, with a content hash for files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ManifestEntry {
    /// base64 of the raw relative path bytes; empty for the root entry.
    pub path: String,
    /// `dir`, `file` or `symlink`.
    pub kind: String,
    /// unix permission bits.
    pub mode: u32,
    /// file size in bytes; zero for directories and symlinks.
    pub size: u64,
    /// sha-256 hex digest for regular files; empty otherwise.
    pub hash: String,
    /// base64 of the symlink target, when the entry is a symlink.
    pub target: Option<String>,
}

/// what a local tree needs from a remote manifest during a differential handback.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct DiffPlan {
    /// manifest path keys of changed or new entries to fetch.
    pub needed: Vec<String>,
    /// bytes needed from the remote side.
    pub needed_bytes: u64,
    /// number of entries in the remote manifest.
    pub entries: u64,
    /// directory modes to apply after the changed entries are extracted.
    pub dir_modes: Vec<(PathBuf, u32)>,
}

/// one entry's header in the archive format.
#[derive(Debug, Serialize, Deserialize)]
struct Header {
    kind: String,
    /// base64 of the raw relative path bytes; empty for the root entry.
    path: String,
    mode: u32,
    size: u64,
    /// base64 of the symlink target, when kind is `symlink`.
    target: Option<String>,
}

#[derive(Debug, Clone)]
struct Entry {
    relative: PathBuf,
    kind: EntryKind,
    mode: u32,
    size: u64,
    target: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Dir,
    File,
    Symlink,
}

/// builds an exact archive of `root` at `archive_path`, calling `progress` as entries are
/// written.
pub fn build_archive(
    root: &Path,
    archive_path: &Path,
    mut progress: impl FnMut(Progress),
) -> Result<Progress, TransferError> {
    let entries = collect(root)?;
    let total_bytes: u64 = entries.iter().map(|entry| entry.size).sum();
    let total_entries = u64::try_from(entries.len()).unwrap_or(u64::MAX);
    if let Some(parent) = archive_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let writer = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(archive_path)?;
    set_private_file(&writer)?;
    let mut writer = BufWriter::new(writer);
    let mut progress_state = Progress {
        bytes_total: total_bytes,
        entries_total: total_entries,
        ..Progress::default()
    };
    progress(progress_state);
    for entry in &entries {
        let header = Header {
            kind: match entry.kind {
                EntryKind::Dir => "dir",
                EntryKind::File => "file",
                EntryKind::Symlink => "symlink",
            }
            .to_owned(),
            path: encode(entry.relative.as_os_str().as_bytes()),
            mode: entry.mode,
            size: entry.size,
            target: entry.target.as_deref().map(encode),
        };
        let line =
            serde_json::to_vec(&header).map_err(|err| TransferError::Archive(err.to_string()))?;
        writer.write_all(&line)?;
        writer.write_all(b"\n")?;
        if entry.kind == EntryKind::File {
            let mut source = File::open(root.join(&entry.relative))?;
            let mut left = entry.size;
            let mut buf = vec![0_u8; 64 * 1024];
            while left > 0 {
                let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
                let read = source.read(buf.get_mut(..want).unwrap_or_default())?;
                if read == 0 {
                    return Err(TransferError::Archive(format!(
                        "{} changed size while archiving",
                        entry.relative.display()
                    )));
                }
                writer.write_all(buf.get(..read).unwrap_or_default())?;
                left = left.saturating_sub(read as u64);
                progress_state.bytes_done = progress_state.bytes_done.saturating_add(read as u64);
                progress(progress_state);
            }
        }
        progress_state.entries_done = progress_state.entries_done.saturating_add(1);
        progress(progress_state);
    }
    writer.flush()?;
    Ok(progress_state)
}

/// extracts `archive_path` into the new directory `staging`, preserving modes and symlinks.
pub fn extract_archive(
    archive_path: &Path,
    staging: &Path,
    mut progress: impl FnMut(Progress),
) -> Result<Progress, TransferError> {
    fs::create_dir_all(staging)?;
    let reader = BufReader::new(File::open(archive_path)?);
    let mut reader = reader;
    let total_bytes = archive_bytes(archive_path)?;
    let mut progress_state = Progress {
        bytes_total: total_bytes,
        entries_total: 0,
        ..Progress::default()
    };
    let mut line = Vec::new();
    let mut dir_modes: Vec<(PathBuf, u32)> = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let header: Header = serde_json::from_slice(&line)
            .map_err(|err| TransferError::Archive(format!("bad header: {err}")))?;
        let relative = decode_path(&header.path, &header.kind)?;
        let full = if relative.as_os_str().is_empty() {
            staging.to_path_buf()
        } else {
            staging.join(&relative)
        };
        match header.kind.as_str() {
            "dir" => {
                fs::create_dir_all(&full)?;
                dir_modes.push((full, header.mode));
            }
            "file" => {
                if relative.as_os_str().is_empty() {
                    return Err(TransferError::Archive(
                        "file entry with empty path".to_owned(),
                    ));
                }
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut out = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&full)?;
                set_private_file(&out)?;
                copy_exact(
                    &mut reader,
                    &mut out,
                    header.size,
                    &mut progress_state,
                    &mut progress,
                )?;
                set_mode(&full, header.mode)?;
            }
            "symlink" => {
                if relative.as_os_str().is_empty() {
                    return Err(TransferError::Archive(
                        "symlink entry with empty path".to_owned(),
                    ));
                }
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)?;
                }
                let target =
                    decode_os(header.target.as_deref().ok_or_else(|| {
                        TransferError::Archive("symlink without target".to_owned())
                    })?)?;
                symlink(target, &full)?;
            }
            other => {
                return Err(TransferError::Archive(format!(
                    "unknown entry kind {other:?}"
                )));
            }
        }
        progress_state.entries_done = progress_state.entries_done.saturating_add(1);
        progress(progress_state);
    }
    progress_state.entries_total = progress_state.entries_done;
    // directories were created writable so extraction could descend into them; apply the
    // archived modes deepest first, including the root entry.
    dir_modes.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, mode) in dir_modes {
        set_mode(&path, mode)?;
    }
    progress(progress_state);
    Ok(progress_state)
}

/// archives `source` and atomically replaces `<projects_dir>/<group>/<name>` with it. extra
/// files in the existing destination are removed; modes and symlinks are preserved.
pub fn sync_project(
    source: &Path,
    projects_dir: &Path,
    group: &str,
    name: &str,
    archive_dir: &Path,
    mut progress: impl FnMut(Progress),
) -> Result<Progress, TransferError> {
    let (_group, _name) = crate::project::parse_key(&format!("{group}/{name}"))?;
    fs::create_dir_all(archive_dir)?;
    let archive = archive_dir.join(format!("sync-{}.archive", uuid::Uuid::new_v4()));
    let result = (|| {
        let archived = build_archive(source, &archive, &mut progress)?;
        apply_archive(
            &archive,
            projects_dir,
            group,
            name,
            &archived,
            &mut progress,
        )
    })();
    drop(fs::remove_file(&archive));
    result
}

/// applies an archive onto `<projects_dir>/<group>/<name>` through a same-filesystem staging
/// directory and atomic renames, so a failure leaves the old project intact.
pub fn apply_archive(
    archive: &Path,
    projects_dir: &Path,
    group: &str,
    name: &str,
    archived: &Progress,
    mut progress: impl FnMut(Progress),
) -> Result<Progress, TransferError> {
    let (group, name) = crate::project::parse_key(&format!("{group}/{name}"))?;
    fs::create_dir_all(projects_dir)?;
    let staging = projects_dir.join(format!(".sa-transfer-{}", uuid::Uuid::new_v4()));
    let outcome = (|| -> Result<Progress, TransferError> {
        let extracted = extract_archive(archive, &staging, |state| {
            let mut shown = *archived;
            shown.entries_done = state.entries_done.min(shown.entries_total);
            progress(shown);
        })?;
        let destination = crate::project::project_path(projects_dir, &group, &name);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let backup = destination
            .parent()
            .unwrap_or(projects_dir)
            .join(format!(".sa-backup-{}", uuid::Uuid::new_v4()));
        let had_destination = destination.exists();
        if had_destination {
            fs::rename(&destination, &backup)?;
        }
        if let Err(err) = fs::rename(&staging, &destination) {
            if had_destination {
                drop(fs::rename(&backup, &destination));
            }
            return Err(TransferError::Io(err));
        }
        if had_destination {
            drop(remove_tree(&backup));
        }
        Ok(extracted)
    })();
    if staging.exists() {
        drop(remove_tree(&staging));
    }
    outcome
}

fn collect(root: &Path) -> Result<Vec<Entry>, TransferError> {
    let metadata = fs::symlink_metadata(root)?;
    if !metadata.is_dir() {
        return Err(TransferError::Archive(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    let mut entries = Vec::new();
    entries.push(Entry {
        relative: PathBuf::new(),
        kind: EntryKind::Dir,
        mode: mode_of(&metadata),
        size: 0,
        target: None,
    });
    for entry in git_aware_walk(root)? {
        push_entry(root, entry, &mut entries)?;
    }
    // `.git` is repository state, not a worktree path: git never applies `.gitignore` to it,
    // and a handover that dropped it would lose history and branches.
    let git = Path::new(".git");
    if fs::symlink_metadata(root.join(git)).is_ok() {
        push_entry(root, git.to_path_buf(), &mut entries)?;
        if fs::symlink_metadata(root.join(git))?.is_dir() {
            collect_into(root, git, &mut entries)?;
        }
    }
    entries.sort_by(|left, right| {
        left.relative
            .as_os_str()
            .as_bytes()
            .cmp(right.relative.as_os_str().as_bytes())
    });
    Ok(entries)
}

/// walks the worktree the way git does, pruning ignored directories and skipping `.git`
/// (which is collected separately and always transferred).
fn git_aware_walk(root: &Path) -> Result<Vec<PathBuf>, TransferError> {
    let walk = ignore::WalkBuilder::new(root)
        // dotfiles are source, not noise: `.github/workflows` and `.gitignore` themselves
        // are transferred.
        .hidden(false)
        // `.gitignore` applies to a directory that is not a repository too.
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| !(entry.depth() == 1 && entry.file_name() == ".git"))
        .build();
    let mut out = Vec::new();
    for entry in walk {
        let entry = entry
            .map_err(|err| TransferError::Archive(format!("walk {}: {err}", root.display())))?;
        if entry.depth() == 0 {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .map_err(|err| TransferError::Archive(err.to_string()))?
            .to_path_buf();
        out.push(relative);
    }
    Ok(out)
}

fn push_entry(root: &Path, relative: PathBuf, out: &mut Vec<Entry>) -> Result<(), TransferError> {
    let full = root.join(&relative);
    let metadata = fs::symlink_metadata(&full)?;
    let mode = mode_of(&metadata);
    if metadata.is_dir() {
        out.push(Entry {
            relative,
            kind: EntryKind::Dir,
            mode,
            size: 0,
            target: None,
        });
    } else if metadata.is_file() {
        out.push(Entry {
            relative,
            kind: EntryKind::File,
            mode,
            size: metadata.len(),
            target: None,
        });
    } else if metadata.file_type().is_symlink() {
        let target = fs::read_link(&full)?;
        out.push(Entry {
            relative,
            kind: EntryKind::Symlink,
            mode,
            size: 0,
            target: Some(target.as_os_str().as_bytes().to_vec()),
        });
    } else {
        return Err(TransferError::Archive(format!(
            "unsupported file type: {}",
            relative.display()
        )));
    }
    Ok(())
}

fn collect_into(root: &Path, relative: &Path, out: &mut Vec<Entry>) -> Result<(), TransferError> {
    let dir = root.join(relative);
    let mut children: Vec<OsString> = fs::read_dir(&dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    children.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    for child in children {
        let child_relative = relative.join(&child);
        push_entry(root, child_relative.clone(), out)?;
        let full = root.join(&child_relative);
        if fs::symlink_metadata(&full)?.is_dir() {
            collect_into(root, &child_relative, out)?;
        }
    }
    Ok(())
}

/// returns the local entries `.gitignore` excludes, so a handback can leave local ignored
/// build output and caches in place instead of deleting them or syncing them to another node.
fn collect_ignored(root: &Path) -> Result<Vec<Entry>, TransferError> {
    let visible: HashSet<PathBuf> = git_aware_walk(root)?.into_iter().collect();
    let mut out = Vec::new();
    collect_ignored_into(root, Path::new(""), &visible, &mut out)?;
    out.sort_by(|left, right| {
        left.relative
            .as_os_str()
            .as_bytes()
            .cmp(right.relative.as_os_str().as_bytes())
    });
    Ok(out)
}

fn collect_ignored_into(
    root: &Path,
    relative: &Path,
    visible: &HashSet<PathBuf>,
    out: &mut Vec<Entry>,
) -> Result<(), TransferError> {
    let dir = root.join(relative);
    let mut children: Vec<OsString> = fs::read_dir(&dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .collect();
    children.sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
    for child in children {
        if relative.as_os_str().is_empty() && child == ".git" {
            continue;
        }
        let child_relative = relative.join(&child);
        if visible.contains(&child_relative) {
            let full = root.join(&child_relative);
            if fs::symlink_metadata(&full)?.is_dir() {
                collect_ignored_into(root, &child_relative, visible, out)?;
            }
        } else {
            push_entry(root, child_relative.clone(), out)?;
            let full = root.join(&child_relative);
            if fs::symlink_metadata(&full)?.is_dir() {
                collect_into(root, &child_relative, out)?;
            }
        }
    }
    Ok(())
}

fn mode_of(metadata: &fs::Metadata) -> u32 {
    metadata.permissions().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) -> Result<(), TransferError> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))?;
    Ok(())
}

fn set_private_file(file: &File) -> Result<(), TransferError> {
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(())
}

fn copy_exact(
    reader: &mut impl Read,
    writer: &mut impl Write,
    size: u64,
    progress: &mut Progress,
    callback: &mut impl FnMut(Progress),
) -> Result<(), TransferError> {
    let mut left = size;
    let mut buf = vec![0_u8; 64 * 1024];
    while left > 0 {
        let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
        let read = reader.read(buf.get_mut(..want).unwrap_or_default())?;
        if read == 0 {
            return Err(TransferError::Archive("archive ended early".to_owned()));
        }
        writer.write_all(buf.get(..read).unwrap_or_default())?;
        left = left.saturating_sub(read as u64);
        progress.bytes_done = progress.bytes_done.saturating_add(read as u64);
        callback(*progress);
    }
    Ok(())
}

fn archive_bytes(path: &Path) -> Result<u64, TransferError> {
    Ok(fs::metadata(path)?.len())
}

fn encode(raw: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(raw)
}

fn decode(raw: &str) -> Result<Vec<u8>, TransferError> {
    base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|err| TransferError::Archive(format!("bad base64: {err}")))
}

fn decode_os(raw: &str) -> Result<OsString, TransferError> {
    Ok(OsString::from_vec(decode(raw)?))
}

fn decode_path(raw: &str, kind: &str) -> Result<PathBuf, TransferError> {
    let bytes = decode(raw)?;
    if bytes.is_empty() {
        if kind == "dir" {
            return Ok(PathBuf::new());
        }
        return Err(TransferError::Archive("empty path".to_owned()));
    }
    let path = PathBuf::from(OsString::from_vec(bytes));
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(TransferError::Archive(format!(
            "unsafe archive path: {}",
            path.display()
        )));
    }
    Ok(path)
}

const fn kind_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Dir => "dir",
        EntryKind::File => "file",
        EntryKind::Symlink => "symlink",
    }
}

/// collects a manifest of every non-gitignored entry under `root` without hashing file
/// contents, so an export can start quickly on a large project.
pub fn manifest_skeleton(root: &Path) -> Result<Vec<ManifestEntry>, TransferError> {
    let entries = collect(root)?;
    Ok(entries
        .iter()
        .map(|entry| ManifestEntry {
            path: encode(entry.relative.as_os_str().as_bytes()),
            kind: kind_name(entry.kind).to_owned(),
            mode: entry.mode,
            size: entry.size,
            hash: String::new(),
            target: entry.target.as_deref().map(encode),
        })
        .collect())
}

/// hashes one file entry in place; directories and symlinks are left alone.
pub fn hash_manifest_entry(root: &Path, entry: &mut ManifestEntry) -> Result<(), TransferError> {
    if entry.kind != "file" || !entry.hash.is_empty() {
        return Ok(());
    }
    let relative = decode_path(&entry.path, &entry.kind)?;
    entry.hash = sha256_file(&root.join(relative))?;
    Ok(())
}

/// builds a manifest of every entry under `root`, hashing regular files so equal content can
/// be reused locally without transferring it.
pub fn build_manifest(
    root: &Path,
    mut progress: impl FnMut(Progress),
) -> Result<Vec<ManifestEntry>, TransferError> {
    let entries = collect(root)?;
    let total_bytes: u64 = entries.iter().map(|entry| entry.size).sum();
    let total_entries = u64::try_from(entries.len()).unwrap_or(u64::MAX);
    let mut state = Progress {
        bytes_total: total_bytes,
        entries_total: total_entries,
        ..Progress::default()
    };
    progress(state);
    let mut manifest = Vec::with_capacity(entries.len());
    for entry in &entries {
        let (kind, hash) = match entry.kind {
            EntryKind::Dir => ("dir", String::new()),
            EntryKind::File => {
                let hash = sha256_file(&root.join(&entry.relative))?;
                state.bytes_done = state.bytes_done.saturating_add(entry.size);
                ("file", hash)
            }
            EntryKind::Symlink => ("symlink", String::new()),
        };
        manifest.push(ManifestEntry {
            path: encode(entry.relative.as_os_str().as_bytes()),
            kind: kind.to_owned(),
            mode: entry.mode,
            size: entry.size,
            hash,
            target: entry.target.as_deref().map(encode),
        });
        state.entries_done = state.entries_done.saturating_add(1);
        progress(state);
    }
    Ok(manifest)
}

fn sha256_file(path: &Path) -> Result<String, TransferError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(buf.get(..read).unwrap_or_default());
    }
    let mut out = String::with_capacity(64);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        write!(out, "{byte:02x}").unwrap_or(());
    }
    Ok(out)
}

/// prepares a staging tree from a remote manifest, hard-linking or copying every unchanged
/// local file and leaving only changed or new entries to fetch.
pub fn prepare_staging(
    local_root: Option<&Path>,
    local_manifest: &[ManifestEntry],
    remote_manifest: &[ManifestEntry],
    staging: &Path,
    mut progress: impl FnMut(Progress),
) -> Result<DiffPlan, TransferError> {
    fs::create_dir_all(staging)?;
    set_private_dir(staging)?;
    let local: HashMap<&str, &ManifestEntry> = local_manifest
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect();
    let total_entries = u64::try_from(remote_manifest.len()).unwrap_or(u64::MAX);
    let mut state = Progress {
        entries_total: total_entries,
        ..Progress::default()
    };
    progress(state);
    let mut plan = DiffPlan {
        entries: total_entries,
        ..DiffPlan::default()
    };
    for entry in remote_manifest {
        let relative = decode_path(&entry.path, &entry.kind)?;
        let full = if relative.as_os_str().is_empty() {
            staging.to_path_buf()
        } else {
            staging.join(&relative)
        };
        match entry.kind.as_str() {
            "dir" => {
                fs::create_dir_all(&full)?;
                plan.dir_modes.push((full, entry.mode));
            }
            "file" => {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)?;
                }
                let reused = local.get(entry.path.as_str()).is_some_and(|known| {
                    known.kind == "file" && known.size == entry.size && known.hash == entry.hash
                });
                let mut copied_ok = false;
                if reused {
                    if let Some(root) = local_root {
                        let source = root.join(&relative);
                        let copied = fs::hard_link(&source, &full)
                            .or_else(|_| fs::copy(&source, &full).map(|_| ()));
                        if copied.is_ok() {
                            set_mode(&full, entry.mode)?;
                            copied_ok = true;
                        }
                    }
                }
                if !copied_ok {
                    plan.needed.push(entry.path.clone());
                    plan.needed_bytes = plan.needed_bytes.saturating_add(entry.size);
                }
            }
            "symlink" => {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)?;
                }
                let target = entry
                    .target
                    .as_deref()
                    .map(decode_os)
                    .transpose()?
                    .unwrap_or_default();
                let reused = local
                    .get(entry.path.as_str())
                    .is_some_and(|known| known.kind == "symlink" && known.target == entry.target);
                if reused {
                    drop(fs::remove_file(&full));
                    symlink(target, &full)?;
                } else {
                    plan.needed.push(entry.path.clone());
                }
            }
            other => {
                return Err(TransferError::Archive(format!(
                    "unknown manifest kind {other:?}"
                )));
            }
        }
        state.entries_done = state.entries_done.saturating_add(1);
        progress(state);
    }
    if let Some(root) = local_root {
        preserve_ignored_local(root, remote_manifest, staging, &mut plan)?;
    }
    Ok(plan)
}

/// copies local gitignored entries into the staging tree so handback leaves them untouched
/// locally, while never fetching remote ignored entries or syncing these anywhere.
fn preserve_ignored_local(
    root: &Path,
    remote_manifest: &[ManifestEntry],
    staging: &Path,
    plan: &mut DiffPlan,
) -> Result<(), TransferError> {
    let remote_paths: HashSet<&str> = remote_manifest
        .iter()
        .map(|entry| entry.path.as_str())
        .collect();
    for entry in collect_ignored(root)? {
        let path_key = encode(entry.relative.as_os_str().as_bytes());
        if remote_paths.contains(path_key.as_str()) {
            continue;
        }
        let full = staging.join(&entry.relative);
        match entry.kind {
            EntryKind::Dir => {
                fs::create_dir_all(&full)?;
                plan.dir_modes.push((full, entry.mode));
            }
            EntryKind::File => {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)?;
                }
                let source = root.join(&entry.relative);
                let copied =
                    fs::hard_link(&source, &full).or_else(|_| fs::copy(&source, &full).map(|_| ()));
                if copied.is_err() {
                    return Err(TransferError::Io(std::io::Error::other(format!(
                        "could not preserve ignored file {}",
                        entry.relative.display()
                    ))));
                }
                set_mode(&full, entry.mode)?;
            }
            EntryKind::Symlink => {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)?;
                }
                drop(fs::remove_file(&full));
                let target = entry.target.map(OsString::from_vec).unwrap_or_default();
                symlink(target, &full)?;
            }
        }
    }
    Ok(())
}

/// applies the directory modes collected while preparing a staging tree, deepest first.
pub fn apply_dir_modes(dir_modes: &[(PathBuf, u32)]) -> Result<(), TransferError> {
    let mut modes = dir_modes.to_vec();
    modes.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, mode) in modes {
        set_mode(&path, mode)?;
    }
    Ok(())
}

/// builds an archive containing only the selected manifest entries (files and symlinks).
pub fn build_selected_archive(
    root: &Path,
    entries: &[ManifestEntry],
    archive_path: &Path,
    mut progress: impl FnMut(Progress),
) -> Result<Progress, TransferError> {
    let selected: Vec<&ManifestEntry> = entries
        .iter()
        .filter(|entry| matches!(entry.kind.as_str(), "file" | "symlink"))
        .collect();
    let total_bytes: u64 = selected.iter().map(|entry| entry.size).sum();
    let total_entries = u64::try_from(selected.len()).unwrap_or(u64::MAX);
    if let Some(parent) = archive_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let writer = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(archive_path)?;
    set_private_file(&writer)?;
    let mut writer = BufWriter::new(writer);
    let mut state = Progress {
        bytes_total: total_bytes,
        entries_total: total_entries,
        ..Progress::default()
    };
    progress(state);
    for entry in selected {
        let relative = decode_path(&entry.path, &entry.kind)?;
        let header = Header {
            kind: entry.kind.clone(),
            path: entry.path.clone(),
            mode: entry.mode,
            size: entry.size,
            target: entry.target.clone(),
        };
        let line =
            serde_json::to_vec(&header).map_err(|err| TransferError::Archive(err.to_string()))?;
        writer.write_all(&line)?;
        writer.write_all(b"\n")?;
        if entry.kind == "file" {
            let mut source = File::open(root.join(&relative))?;
            let mut left = entry.size;
            let mut buf = vec![0_u8; 64 * 1024];
            while left > 0 {
                let want = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
                let read = source.read(buf.get_mut(..want).unwrap_or_default())?;
                if read == 0 {
                    return Err(TransferError::Archive(format!(
                        "{} changed size while archiving",
                        relative.display()
                    )));
                }
                writer.write_all(buf.get(..read).unwrap_or_default())?;
                left = left.saturating_sub(read as u64);
                state.bytes_done = state.bytes_done.saturating_add(read as u64);
                progress(state);
            }
        }
        state.entries_done = state.entries_done.saturating_add(1);
        progress(state);
    }
    writer.flush()?;
    Ok(state)
}

/// atomically swaps a prepared staging directory into `<projects_dir>/<group>/<name>`.
pub fn swap_staging(
    staging: &Path,
    projects_dir: &Path,
    group: &str,
    name: &str,
) -> Result<(), TransferError> {
    let (group, name) = crate::project::parse_key(&format!("{group}/{name}"))?;
    let destination = crate::project::project_path(projects_dir, &group, &name);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    let backup = destination
        .parent()
        .unwrap_or(projects_dir)
        .join(format!(".sa-backup-{}", uuid::Uuid::new_v4()));
    let had_destination = destination.exists();
    if had_destination {
        fs::rename(&destination, &backup)?;
    }
    if let Err(err) = fs::rename(staging, &destination) {
        if had_destination {
            drop(fs::rename(&backup, &destination));
        }
        return Err(TransferError::Io(err));
    }
    if had_destination {
        drop(remove_tree(&backup));
    }
    Ok(())
}

fn set_private_dir(path: &Path) -> Result<(), TransferError> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// removes a file or directory tree, making read-only entries writable first.
pub fn remove_tree(path: &Path) -> Result<(), TransferError> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if metadata.file_type().is_symlink() || metadata.is_file() {
        fs::remove_file(path)?;
        return Ok(());
    }
    make_writable(path)?;
    fs::remove_dir_all(path)?;
    Ok(())
}

fn make_writable(path: &Path) -> Result<(), TransferError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    let mode = metadata.permissions().mode();
    if metadata.is_dir() {
        if mode & 0o700 != 0o700 {
            fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
        }
        for child in fs::read_dir(path)? {
            let child = child?;
            make_writable(&child.path())?;
        }
    } else if metadata.is_file() && mode & 0o600 != 0o600 {
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o600))?;
    }
    Ok(())
}
