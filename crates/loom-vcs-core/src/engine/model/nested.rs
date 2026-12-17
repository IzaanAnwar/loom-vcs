//! Nested repositories inside a working copy.
//!
//! jj skips every file under a directory that holds a `.git` or `.jj` entry, and git treats such a directory as a
//! separate repository. An agent that runs `git init` in a subdirectory (a test fixture, a vendored tool) would then
//! have files that exist only on disk. loom-vcs keeps git's meaning (the nested files are not part of the change),
//! and still saves them: each snapshot finds nested repositories and records their files (never their `.git`) in a
//! hidden backup commit on top of the change, kept by the ref `refs/loom-vcs/nested/<working copy>` in the operation
//! log.

use std::path::Path;
use std::sync::Arc;

use jj_lib::backend::MergedTreeValue;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};

use super::block_on;
use super::place::on_disk;
use crate::error::{EngineContext as _, Error, Result};

const REPO_MARKERS: &[&str] = &[".git", ".jj"];

#[derive(Default)]
pub(crate) struct NestedRepos {
    /// The nested repositories' directories, relative to the working copy root.
    pub dirs: Vec<String>,
    /// Their files that are not part of the change.
    pub files: Vec<(RepoPathBuf, MergedTreeValue)>,
}

fn is_repo_dir(dir: &Path) -> bool {
    REPO_MARKERS.iter().any(|m| dir.join(m).symlink_metadata().is_ok())
}

/// Whether `path` is in a nested repository of the working copy at `root`.
pub(crate) fn is_in_repo(root: &Path, path: &RepoPath) -> Result<bool> {
    let file = path.to_fs_path(root).ctx("a path on disk")?;
    Ok(file.ancestors().skip(1).take_while(|dir| *dir != root).any(is_repo_dir))
}

/// Finds nested repositories under `root` (skipping ignored directories) and reads their files. Files `change` has
/// are part of it, as in git, whatever was made around them.
pub(crate) fn find(root: &Path, change: &MergedTree) -> Result<NestedRepos> {
    let mut found = NestedRepos::default();
    let ignores =
        GitIgnoreFile::empty().chain_with_file(RepoPath::root(), root.join(".gitignore")).ctx("reading .gitignore")?;
    let mut paths = vec![];
    walk(root, RepoPathBuf::root(), ignores, false, &mut found.dirs, &mut paths)?;
    for path in paths {
        if block_on(change.path_value(&path)).ctx("reading a path")?.is_absent() {
            let value = on_disk(root, change.store(), &path, &Merge::absent())?;
            found.files.push((path, value));
        }
    }
    Ok(found)
}

fn walk(
    disk: &Path,
    repo: RepoPathBuf,
    ignores: Arc<GitIgnoreFile>,
    inside: bool,
    dirs: &mut Vec<String>,
    files: &mut Vec<RepoPathBuf>,
) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(disk)
        .map_err(Error::io(disk.display()))?
        .collect::<std::result::Result<_, _>>()
        .map_err(Error::io(disk.display()))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if REPO_MARKERS.contains(&name) {
            continue;
        }
        let path = repo.join(jj_lib::repo_path::RepoPathComponent::new(name).ctx("a path component")?);
        let disk_path = entry.path();
        let kind = entry.file_type().map_err(Error::io(disk_path.display()))?;
        if kind.is_dir() {
            if ignores.matches_dir(&path) {
                continue;
            }
            let nested_here = !inside && is_repo_dir(&disk_path);
            if nested_here {
                dirs.push(path.as_internal_file_string().to_string());
            }
            let child = ignores.chain_with_file(&path, disk_path.join(".gitignore")).ctx("reading .gitignore")?;
            walk(&disk_path, path, child, inside || nested_here, dirs, files)?;
        } else if inside && !ignores.matches_file(&path) {
            files.push(path);
        }
    }
    Ok(())
}
