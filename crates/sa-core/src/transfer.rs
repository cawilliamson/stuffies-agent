//! exact project directory transfer: a self-contained archive format that preserves file
//! modes, symlinks and all entries (including `.git` and ignored files), and an atomic swap
//! into a project path.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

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
    collect_into(root, Path::new(""), &mut entries)?;
    Ok(entries)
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
        let full = root.join(&child_relative);
        let metadata = fs::symlink_metadata(&full)?;
        let mode = mode_of(&metadata);
        if metadata.is_dir() {
            out.push(Entry {
                relative: child_relative.clone(),
                kind: EntryKind::Dir,
                mode,
                size: 0,
                target: None,
            });
            collect_into(root, &child_relative, out)?;
        } else if metadata.is_file() {
            out.push(Entry {
                relative: child_relative,
                kind: EntryKind::File,
                mode,
                size: metadata.len(),
                target: None,
            });
        } else if metadata.file_type().is_symlink() {
            let target = fs::read_link(&full)?;
            out.push(Entry {
                relative: child_relative,
                kind: EntryKind::Symlink,
                mode,
                size: 0,
                target: Some(target.as_os_str().as_bytes().to_vec()),
            });
        } else {
            return Err(TransferError::Archive(format!(
                "unsupported file type: {}",
                child_relative.display()
            )));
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
