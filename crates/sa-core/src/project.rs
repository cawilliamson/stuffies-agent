//! projects under `<app_dir>/projects`: the only directories a session may work in.
//!
//! a project is two levels deep, `<group>/<name>`, so group-wide context and skills can be
//! layered over global ones without every project repeating them.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// why a project operation failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ProjectError {
    /// the group or name is not a safe path component.
    #[error("invalid project name {0:?}: use a plain directory name")]
    InvalidName(String),
    /// a directory with that group and name already exists.
    #[error("project already exists: {0}")]
    Exists(String),
    /// the filesystem refused an operation.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// the clone failed.
    #[error("clone failed: {0}")]
    Clone(String),
    /// active sessions still work in the project.
    #[error("project is in use by {0} active session(s); close them first")]
    InUse(usize),
    /// updating the project from its upstream failed.
    #[error("update failed: {0}")]
    Sync(String),
    /// no project exists at that group and name.
    #[error("no such project: {0}")]
    NotFound(String),
    /// the group still holds one or more projects.
    #[error("group {0} is not empty; delete its projects first")]
    GroupNotEmpty(String),
}

/// one project, as a group and a name under the projects root.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Project {
    /// the group directory, e.g. `work`.
    pub group: String,
    /// the project directory, e.g. `stuffies-agent`.
    pub name: String,
    /// the project root on disk.
    pub path: PathBuf,
}

impl Project {
    /// the `group/name` key the interface and the wire use.
    #[must_use]
    pub fn key(&self) -> String {
        format!("{}/{}", self.group, self.name)
    }

    /// the display name, which is the project's own directory name.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.name
    }
}

/// whether `part` is a plain directory name with no traversal.
/// temporary staging/backup names used while a project is transferred; never listed.
fn transfer_temp(name: &str) -> bool {
    name.starts_with(".sa-transfer-") || name.starts_with(".sa-backup-")
}

fn valid_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part
            .chars()
            .any(|c| c == '/' || c == '\\' || c == '\0' || c.is_control())
}

/// parses a `group/name` key. rejects anything that is not exactly two safe components.
pub fn parse_key(key: &str) -> Result<(String, String), ProjectError> {
    let mut parts = key.split('/');
    let (Some(group), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ProjectError::InvalidName(key.to_owned()));
    };
    if !valid_component(group) {
        return Err(ProjectError::InvalidName(group.to_owned()));
    }
    if !valid_component(name) {
        return Err(ProjectError::InvalidName(name.to_owned()));
    }
    Ok((group.to_owned(), name.to_owned()))
}

/// the directory a project lives at.
#[must_use]
pub fn project_path(root: &Path, group: &str, name: &str) -> PathBuf {
    root.join(group).join(name)
}

/// every group directory under `root`, sorted. includes groups with no projects.
#[must_use]
pub fn groups(root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|group| valid_component(group) && !transfer_temp(group))
        .collect();
    out.sort();
    out
}

/// every project under `root`, groups and names sorted.
#[must_use]
pub fn list(root: &Path) -> Vec<Project> {
    let Ok(groups) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for group_entry in groups.flatten() {
        if !group_entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let group = group_entry.file_name().to_string_lossy().into_owned();
        if !valid_component(&group) || transfer_temp(&group) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(group_entry.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !valid_component(&name) || transfer_temp(&name) {
                continue;
            }
            out.push(Project {
                group: group.clone(),
                name,
                path: entry.path(),
            });
        }
    }
    out.sort_by(|left, right| (&left.group, &left.name).cmp(&(&right.group, &right.name)));
    out
}

/// counts regular files and directories below `root`, skipping `.git`.
///
/// this is what the project picker shows: a rough sense of how much is in a project without
/// walking git's own object store. hidden entries count, ignored build output does not.
#[must_use]
pub fn count_entries(root: &Path) -> (u64, u64) {
    let walk = ignore::WalkBuilder::new(root)
        .standard_filters(false)
        .hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    let mut files = 0_u64;
    let mut folders = 0_u64;
    for entry in walk.flatten() {
        if entry.depth() == 0 {
            continue;
        }
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            folders = folders.saturating_add(1);
        } else {
            files = files.saturating_add(1);
        }
    }
    (files, folders)
}

/// the project a directory belongs to, when it is under `root/<group>/<name>`.
#[must_use]
pub fn containing(root: &Path, directory: &Path) -> Option<Project> {
    let root = std::fs::canonicalize(root).ok()?;
    let directory = std::fs::canonicalize(directory).ok()?;
    let relative = directory.strip_prefix(&root).ok()?;
    let mut parts = relative.components();
    let group = parts.next()?.as_os_str().to_str()?.to_owned();
    let name = parts.next()?.as_os_str().to_str()?.to_owned();
    if !valid_component(&group) || !valid_component(&name) {
        return None;
    }
    let path = root.join(&group).join(&name);
    Some(Project { group, name, path })
}

/// creates a project directory, cloning `url` into it when one is given.
///
/// # Errors
///
/// invalid names, an existing directory, or a clone that failed. a clone that fails leaves
/// no partial project behind.
pub fn create(
    root: &Path,
    group: &str,
    name: &str,
    url: Option<&str>,
) -> Result<Project, ProjectError> {
    create_with_progress(root, group, name, url, |_| {})
}

/// creates a project directory, cloning `url` into it when one is given, reporting the
/// current stage (`fetching`, `checking out`, `done`) as it goes.
///
/// # Errors
///
/// invalid names, an existing directory, or a clone that failed. a clone that fails leaves
/// no partial project behind.
pub fn create_with_progress(
    root: &Path,
    group: &str,
    name: &str,
    url: Option<&str>,
    mut progress: impl FnMut(&str),
) -> Result<Project, ProjectError> {
    if !valid_component(group) {
        return Err(ProjectError::InvalidName(group.to_owned()));
    }
    if !valid_component(name) {
        return Err(ProjectError::InvalidName(name.to_owned()));
    }
    let path = project_path(root, group, name);
    if path.exists() {
        return Err(ProjectError::Exists(path.display().to_string()));
    }
    std::fs::create_dir_all(root.join(group))?;
    let url = url.map(str::trim).filter(|url| !url.is_empty());
    if let Some(url) = url {
        if let Err(err) = clone_with_progress(url, &path, &mut progress) {
            drop(std::fs::remove_dir_all(&path));
            return Err(err);
        }
    } else {
        std::fs::create_dir_all(&path)?;
    }
    Ok(Project {
        group: group.to_owned(),
        name: name.to_owned(),
        path,
    })
}

/// creates an empty group directory. refuses an existing group.
///
/// # Errors
///
/// an invalid name, an existing group, or a filesystem error.
pub fn create_group(root: &Path, group: &str) -> Result<(), ProjectError> {
    if !valid_component(group) {
        return Err(ProjectError::InvalidName(group.to_owned()));
    }
    std::fs::create_dir_all(root)?;
    let path = root.join(group);
    if path.exists() {
        return Err(ProjectError::Exists(path.display().to_string()));
    }
    std::fs::create_dir_all(&path)?;
    Ok(())
}

/// removes an empty group directory.
///
/// # Errors
///
/// an invalid name, a missing group, a non-empty group, or a filesystem error.
pub fn delete_group(root: &Path, group: &str) -> Result<(), ProjectError> {
    if !valid_component(group) {
        return Err(ProjectError::InvalidName(group.to_owned()));
    }
    let path = root.join(group);
    if !path.is_dir() {
        return Err(ProjectError::NotFound(group.to_owned()));
    }
    let empty = std::fs::read_dir(&path)?.next().is_none();
    if !empty {
        return Err(ProjectError::GroupNotEmpty(group.to_owned()));
    }
    std::fs::remove_dir(&path)?;
    Ok(())
}

/// removes a project directory.
///
/// # Errors
///
/// an invalid name, a missing project, or a filesystem error.
pub fn delete(root: &Path, group: &str, name: &str) -> Result<(), ProjectError> {
    if !valid_component(group) {
        return Err(ProjectError::InvalidName(group.to_owned()));
    }
    if !valid_component(name) {
        return Err(ProjectError::InvalidName(name.to_owned()));
    }
    let path = project_path(root, group, name);
    if !path.is_dir() {
        return Err(ProjectError::NotFound(format!("{group}/{name}")));
    }
    crate::transfer::remove_tree(&path)
        .map_err(|err| ProjectError::Io(std::io::Error::other(err.to_string())))?;
    Ok(())
}

/// what happened when a project was checked for the latest upstream commit.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Update {
    /// the project is not a git repository, so there is nothing to pull.
    NotRepository,
    /// the branch already points at the latest upstream commit.
    UpToDate,
    /// the worktree had uncommitted or untracked changes, so nothing was changed.
    Dirty,
    /// the branch and upstream diverged, so a fast-forward was not possible.
    Diverged,
    /// the branch has no upstream tracking branch to pull from.
    NoUpstream,
    /// HEAD is detached or unborn, so there is no branch to update.
    Detached,
    /// the branch was fast-forwarded to the latest upstream commit.
    Updated {
        /// the commit the branch pointed at before.
        from: String,
        /// the commit the branch points at now.
        to: String,
    },
}

/// fetches the project's upstream branch and fast-forwards to it when the worktree is clean.
///
/// pending local changes always win: a dirty worktree is left untouched. a diverged branch
/// or a detached head is also left untouched. failures to reach the remote are returned as
/// errors so the interface can say why the update did not happen.
///
/// # Errors
///
/// filesystem or git failures reading the repository, fetching, checking out or moving the
/// branch.
pub fn update(path: &Path) -> Result<Update, ProjectError> {
    use gix::bstr::ByteSlice as _;
    use gix::remote::Direction;

    let sync = |err: gix::Error| ProjectError::Sync(err.to_string());
    if !path.join(".git").exists() {
        return Ok(Update::NotRepository);
    }
    let mut repo = gix::open(path).map_err(sync)?;
    {
        repo.committer_or_set_generic_fallback().map_err(sync)?;
    }
    let head = repo.head().map_err(sync)?;
    if head.is_detached() || head.is_unborn() {
        return Ok(Update::Detached);
    }
    let Some(branch_name) = head.referent_name().map(ToOwned::to_owned) else {
        return Ok(Update::Detached);
    };
    let Some(tracking) = repo
        .branch_remote_tracking_ref_name(branch_name.as_ref(), Direction::Fetch)
        .transpose()
        .map_err(sync)?
    else {
        return Ok(Update::NoUpstream);
    };
    let Some(remote_name) = repo.branch_remote_name(branch_name.shorten(), Direction::Fetch) else {
        return Ok(Update::NoUpstream);
    };
    let remote = repo.find_remote(remote_name.as_bstr()).map_err(sync)?;

    // uncommitted or untracked work in the project blocks the update before any fetch: a
    // clean checkout is the only one we will replace.
    {
        let mut status = repo
            .status(gix::progress::Discard)
            .map_err(sync)?
            .into_iter(std::iter::empty::<gix::bstr::BString>())
            .map_err(sync)?;
        if let Some(item) = status.next() {
            item.map_err(sync)?;
            return Ok(Update::Dirty);
        }
    }

    let connection = remote.connect(Direction::Fetch).map_err(sync)?;
    let prepare = connection
        .prepare_fetch(
            gix::progress::Discard,
            gix::remote::ref_map::Options::default(),
        )
        .map_err(sync)?;
    let interrupt = AtomicBool::new(false);
    prepare
        .receive(gix::progress::Discard, &interrupt)
        .map_err(sync)?;

    let current = repo.head_id().map_err(sync)?.detach();
    let target = repo
        .find_reference(&tracking)
        .map_err(sync)?
        .peel_to_id()
        .map_err(sync)?
        .detach();
    if current == target {
        return Ok(Update::UpToDate);
    }
    if !repo.is_ancestor(current, target).map_err(sync)? {
        // the local branch already contains the upstream tip, or the two have diverged.
        // either way there is nothing safe to fast-forward to.
        return Ok(if repo.is_ancestor(target, current).map_err(sync)? {
            Update::UpToDate
        } else {
            Update::Diverged
        });
    }
    let workdir = repo
        .workdir()
        .ok_or_else(|| ProjectError::Sync("repository has no worktree".to_owned()))?
        .to_path_buf();

    let target_tree = repo
        .find_commit(target)
        .map_err(sync)?
        .tree_id()
        .map_err(sync)?
        .detach();
    let mut new_index = repo.index_from_tree(&target_tree).map_err(sync)?;
    let old_index = repo.index_or_empty().map_err(sync)?;
    let kept: std::collections::HashSet<Vec<u8>> = new_index
        .entries()
        .iter()
        .map(|entry| entry.path(&new_index).as_bytes().to_vec())
        .collect();
    {
        use std::os::unix::ffi::OsStrExt as _;
        for entry in old_index.entries() {
            let path = entry.path(&old_index);
            if kept.contains(path.as_bytes()) {
                continue;
            }
            let file = workdir.join(std::ffi::OsStr::from_bytes(path.as_bytes()));
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(ProjectError::Io(err)),
            }
            let mut parent = file.parent();
            while let Some(dir) = parent {
                if dir == workdir || std::fs::remove_dir(dir).is_err() {
                    break;
                }
                parent = dir.parent();
            }
        }
    }

    let mut options = repo
        .checkout_options(gix::worktree::stack::state::attributes::Source::IdMapping)
        .map_err(sync)?;
    options.destination_is_initially_empty = false;
    options.overwrite_existing = true;
    let progress = gix::progress::Discard;
    let outcome = gix_worktree_state::checkout(
        &mut new_index,
        &workdir,
        repo.objects
            .clone()
            .into_arc()
            .map_err(|err| ProjectError::Sync(err.to_string()))?,
        &progress,
        &progress,
        &interrupt,
        options,
    )
    .map_err(sync)?;
    if !outcome.errors.is_empty() {
        return Err(ProjectError::Sync(format!(
            "checkout left {} path(s) unwritten",
            outcome.errors.len()
        )));
    }
    new_index
        .write(
            gix::index::write::Options::default(),
            gix_fs::SharedPermissions::default(),
        )
        .map_err(sync)?;
    repo.find_reference(&branch_name)
        .map_err(sync)?
        .set_target_id(target, "pull: fast-forward")
        .map_err(sync)?;

    Ok(Update::Updated {
        from: current.to_string(),
        to: target.to_string(),
    })
}

/// clones `url` into `path` with gix, reporting the stage as it moves through fetch and
/// checkout. blocks the calling thread.
fn clone_with_progress(
    url: &str,
    path: &Path,
    progress: &mut impl FnMut(&str),
) -> Result<(), ProjectError> {
    progress("fetching");
    let mut prepare =
        gix::prepare_clone(url, path).map_err(|err| ProjectError::Clone(err.to_string()))?;
    let interrupt = AtomicBool::new(false);
    let (mut checkout, _) = prepare
        .fetch_then_checkout(gix::progress::Discard, &interrupt)
        .map_err(|err| ProjectError::Clone(err.to_string()))?;
    progress("checking out");
    checkout
        .main_worktree(gix::progress::Discard, &interrupt)
        .map_err(|err| ProjectError::Clone(err.to_string()))?;
    progress("done");
    Ok(())
}

#[cfg(test)]
#[expect(clippy::expect_used, reason = "tests assert by panicking")]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_exactly_two_safe_components() {
        assert_eq!(
            parse_key("work/sa").expect("valid"),
            ("work".to_owned(), "sa".to_owned())
        );
        for bad in ["", "work", "work/", "/name", "a/b/c", "../x", "work/.."] {
            assert!(parse_key(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn groups_lists_every_group_even_when_empty() {
        let root = tempfile::tempdir().expect("tempdir");
        create(root.path(), "work", "a", None).expect("create");
        std::fs::create_dir_all(root.path().join("home")).expect("dirs");
        assert_eq!(groups(root.path()), ["home", "work"]);
    }

    #[test]
    fn a_group_can_be_created_and_is_refused_twice() {
        let root = tempfile::tempdir().expect("tempdir");
        create_group(root.path(), "work").expect("create group");
        assert!(root.path().join("work").is_dir());
        assert!(matches!(
            create_group(root.path(), "work"),
            Err(ProjectError::Exists(_))
        ));
        assert!(create_group(root.path(), "../x").is_err());
    }

    #[test]
    fn deleting_a_group_requires_it_to_be_empty() {
        let root = tempfile::tempdir().expect("tempdir");
        create_group(root.path(), "work").expect("create group");
        create(root.path(), "work", "a", None).expect("create");
        assert!(matches!(
            delete_group(root.path(), "work"),
            Err(ProjectError::GroupNotEmpty(_))
        ));
        delete(root.path(), "work", "a").expect("delete project");
        delete_group(root.path(), "work").expect("delete empty group");
        assert!(!root.path().join("work").exists());
    }

    #[test]
    fn deleting_removes_the_project_directory() {
        let root = tempfile::tempdir().expect("tempdir");
        let project = create(root.path(), "work", "a", None).expect("create");
        delete(root.path(), "work", "a").expect("delete");
        assert!(!project.path.exists(), "the directory is gone");
        assert!(matches!(
            delete(root.path(), "work", "a"),
            Err(ProjectError::NotFound(_))
        ));
    }

    #[test]
    fn listing_is_sorted_by_group_then_name() {
        let root = tempfile::tempdir().expect("tempdir");
        for (group, name) in [("work", "z"), ("work", "a"), ("home", "b")] {
            create(root.path(), group, name, None).expect("create");
        }
        let keys: Vec<String> = list(root.path()).iter().map(Project::key).collect();
        assert_eq!(keys, ["home/b", "work/a", "work/z"]);
    }
}
