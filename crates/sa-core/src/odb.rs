//! the loose object store a checkpoint lives in.
//!
//! a checkpoint is written into a bare git directory of our own, and that directory only ever
//! holds objects we put there: no packs, no deltas, no alternates, and never a fetch. that
//! makes it a directory of zlib-compressed files named for their own sha-1, which is all this
//! module reads and writes.
//!
//! what is *not* re-derived is the object format. encoding a tree or a commit, and naming the
//! result, is `gix-object`'s; the store here is only the placement and the compression, which
//! is why what lands on disk is what git reads back.
//!
//! the git binary was the alternative. it decides what a worktree holds — ignore rules, file
//! modes, symlinks — but it is a runtime dependency the daemon should not have and costs a
//! process per snapshot, and the risk is now covered by tests rather than by the choice of
//! implementation: the scenarios read every checkpoint back with real git, so a store we write
//! and git cannot read is a red build rather than a surprise at restore time. the walk uses
//! the `ignore` crate for git's ignore semantics; the tree and the commit use `gix-object`,
//! `gix-hash`, `gix-discover` and `gix-ref`. the `gix` facade is not used: it carries the
//! network protocol, the transport, revspec parsing, the diff engine and the index, none of
//! which a store of loose objects we wrote ourselves ever reaches.

use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use gix_hash::{Kind as HashKind, ObjectId};
use gix_object::{Kind, WriteTo};

use crate::workspace::WorkspaceError;

/// a store that never leaves the machine it was written on, so the hash kind is fixed.
const HASH: HashKind = HashKind::Sha1;

/// distinguishes the temporary file one write is assembling from another in the same
/// directory. the counter is process-local; the process id in the name is not.
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// a bare git directory holding loose objects, and nothing else.
#[derive(Debug, Clone)]
pub struct Loose {
    dir: PathBuf,
}

impl Loose {
    /// the store at `dir`, which need not exist yet.
    #[must_use]
    pub fn at(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    /// whether `dir` already holds a store.
    #[must_use]
    pub fn is_initialised(dir: &Path) -> bool {
        dir.join("HEAD").is_file()
    }

    /// creates the bare directory a store lives in, if it is not there already.
    ///
    /// this is `git init --bare` minus the parts git only writes for a human to read: no
    /// hooks, no description, no sample excludes. a store we own needs `HEAD`, the object
    /// directory and the reference root, and git reads it as a repository with exactly those.
    pub fn create(dir: &Path) -> Result<Self, WorkspaceError> {
        for sub in ["objects", "refs/heads", "refs/tags"] {
            fs::create_dir_all(dir.join(sub))?;
        }
        let head = dir.join("HEAD");
        if !head.is_file() {
            fs::write(&head, b"ref: refs/heads/main\n")?;
        }
        let config = dir.join("config");
        if !config.is_file() {
            fs::write(
                &config,
                b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
            )?;
        }
        Ok(Self::at(dir))
    }

    /// writes one object and returns the id it is stored under.
    ///
    /// the object is named before it is written, so a write that fails leaves the previous
    /// object of that name untouched: the temporary file is only renamed into place once it
    /// is complete.
    pub fn write(&self, object: &dyn WriteTo) -> Result<ObjectId, WorkspaceError> {
        let mut body = Vec::with_capacity(object.size() as usize);
        object
            .write_to(&mut body)
            .map_err(|err| WorkspaceError::Git(err.to_string()))?;
        self.write_buf(object.kind(), &body)
    }

    /// writes one blob, whose content is the file a checkpoint recorded.
    pub fn write_blob(&self, bytes: &[u8]) -> Result<ObjectId, WorkspaceError> {
        self.write_buf(Kind::Blob, bytes)
    }

    fn write_buf(&self, kind: Kind, body: &[u8]) -> Result<ObjectId, WorkspaceError> {
        let id = gix_object::compute_hash(HASH, kind, body)
            .map_err(|err| WorkspaceError::Git(err.to_string()))?;
        let hex = id.to_string();
        let Some((dir_name, file_name)) = hex.split_at_checked(2) else {
            return Err(WorkspaceError::Git(format!("object id {hex} is too short")));
        };
        let dir = self.dir.join("objects").join(dir_name);
        let path = dir.join(file_name);
        // the id is the content, so an object already at that name is the object we were
        // about to write.
        if path.is_file() {
            return Ok(id);
        }
        fs::create_dir_all(&dir)?;

        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&gix_object::encode::loose_header(kind, body.len() as u64))?;
        encoder.write_all(body)?;
        let compressed = encoder.finish()?;

        let temp = dir.join(format!(
            "tmp_obj_{}_{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&temp, compressed)?;
        fs::rename(&temp, &path)?;
        Ok(id)
    }

    /// the kind and content of one object, or `None` when the store does not hold it.
    pub fn read(&self, id: ObjectId) -> Result<Option<(Kind, Vec<u8>)>, WorkspaceError> {
        let hex = id.to_string();
        let Some((dir_name, file_name)) = hex.split_at_checked(2) else {
            return Ok(None);
        };
        let path = self.dir.join("objects").join(dir_name).join(file_name);
        let file = match fs::File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let mut raw = Vec::new();
        ZlibDecoder::new(file).read_to_end(&mut raw)?;
        let (kind, body) = split_header(&raw)?;
        Ok(Some((kind, body.to_vec())))
    }
}

/// splits `"<kind> <size>\0"` off the front of a stored object.
///
/// the size is checked against what was decompressed: a store whose file no longer matches
/// the name it is filed under is corruption, and reading it back as an object would carry
/// that corruption into a restore.
fn split_header(raw: &[u8]) -> Result<(Kind, &[u8]), WorkspaceError> {
    let corrupt = |why: &str| WorkspaceError::Git(format!("object header: {why}"));
    let end = raw
        .iter()
        .position(|byte| *byte == 0)
        .ok_or_else(|| corrupt("no terminator"))?;
    let header_bytes = raw.get(..end).ok_or_else(|| corrupt("no header"))?;
    let header =
        std::str::from_utf8(header_bytes).map_err(|err| corrupt(&format!("not utf-8: {err}")))?;
    let (kind, size) = header.split_once(' ').ok_or_else(|| corrupt("no size"))?;
    let kind =
        Kind::from_bytes(kind.as_bytes()).map_err(|err| WorkspaceError::Git(err.to_string()))?;
    let size: usize = size
        .parse()
        .map_err(|err| corrupt(&format!("size is not a number: {err}")))?;
    let body = raw
        .get(end.saturating_add(1)..)
        .ok_or_else(|| corrupt("no body"))?;
    if body.len() != size {
        return Err(corrupt("size does not match the content"));
    }
    Ok((kind, body))
}
