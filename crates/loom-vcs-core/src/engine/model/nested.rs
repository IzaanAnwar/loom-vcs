//! Nested repositories inside a working copy.
//!
//! jj skips every file under a directory that holds a `.git` or `.jj` entry, and git treats such a directory as a
//! separate repository. An agent that runs `git init` in a subdirectory (a test fixture, a vendored tool) would then
//! have files that exist only on disk. loom vcs keeps git's meaning (the nested files are not part of the change),
//! and still saves them: each snapshot finds nested repositories and records their files (never their `.git`) in a
//! hidden backup commit on top of the change, kept by the ref `refs/loom/nested/<working copy>` in the operation log.

use std::path::Path;
use std::sync::Arc;

use jj_lib::backend::{CopyId, TreeValue};
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};

use crate::error::{EngineContext as _, Error, Result};

const REPO_MARKERS: &[&str] = &[".git", ".jj"];

pub(crate) enum NestedFile {
    File { path: RepoPathBuf, bytes: Vec<u8>, executable: bool },
    Symlink { path: RepoPathBuf, target: String },
}

#[derive(Default)]
pub(crate) struct NestedRepos {
    /// The nested repositories' directories, relative to the working copy root.
    pub dirs: Vec<String>,
    pub files: Vec<NestedFile>,
}

fn is_repo_dir(dir: &Path) -> bool {
    REPO_MARKERS.iter().any(|m| dir.join(m).symlink_metadata().is_ok())
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    false
}

/// Finds nested repositories under `root` (skipping ignored directories) and reads their files.
pub(crate) fn find(root: &Path) -> Result<NestedRepos> {
    let mut found = NestedRepos::default();
    let ignores =
        GitIgnoreFile::empty().chain_with_file(RepoPath::root(), root.join(".gitignore")).ctx("reading .gitignore")?;
    walk(root, RepoPathBuf::root(), ignores, false, &mut found)?;
    Ok(found)
}

fn walk(
    disk: &Path,
    repo: RepoPathBuf,
    ignores: Arc<GitIgnoreFile>,
    inside: bool,
    found: &mut NestedRepos,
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
                found.dirs.push(path.as_internal_file_string().to_string());
            }
            let child = ignores.chain_with_file(&path, disk_path.join(".gitignore")).ctx("reading .gitignore")?;
            walk(&disk_path, path, child, inside || nested_here, found)?;
        } else if inside && !ignores.matches_file(&path) {
            if kind.is_symlink() {
                let target = std::fs::read_link(&disk_path).map_err(Error::io(disk_path.display()))?;
                if let Some(target) = target.to_str() {
                    found.files.push(NestedFile::Symlink { path, target: target.to_string() });
                }
            } else {
                let meta = entry.metadata().map_err(Error::io(disk_path.display()))?;
                let bytes = std::fs::read(&disk_path).map_err(Error::io(disk_path.display()))?;
                found.files.push(NestedFile::File { path, bytes, executable: is_executable(&meta) });
            }
        }
    }
    Ok(())
}

/// The tree value for a nested file, writing its content to the store.
pub(crate) async fn tree_value(store: &jj_lib::store::Store, file: &NestedFile) -> Result<(RepoPathBuf, TreeValue)> {
    Ok(match file {
        NestedFile::File { path, bytes, executable } => {
            let id = store
                .write_file(path, &mut futures::io::Cursor::new(bytes.clone()))
                .await
                .ctx("saving a nested file")?;
            (path.clone(), TreeValue::File { id, executable: *executable, copy_id: CopyId::placeholder() })
        }
        NestedFile::Symlink { path, target } => {
            let id = store.write_symlink(path, target).await.ctx("saving a nested symlink")?;
            (path.clone(), TreeValue::Symlink(id))
        }
    })
}
