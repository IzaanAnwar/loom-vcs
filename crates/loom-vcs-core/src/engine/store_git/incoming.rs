//! Where jj writes objects and refs until they are published.
//!
//! Each open store has a git directory of its own whose `alternates` name the store's, so jj reads everything the store
//! holds and writes only here. Nobody else looks in it: what a killed or failed writer left never becomes part of the
//! store. The next process to take the directory sets that aside.
//!
//! ```text
//! <store>/incoming/<n>/git_target   the two files jj opens its git repository and its metadata tables by;
//! <store>/incoming/<n>/extra        the tables are the store's own
//! <store>/incoming/<n>/git/         the git directory
//! ```

use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::{BRIDGE_DIR, TORN_DIR, free_name};
use crate::error::{Error, Result};

#[derive(Debug)]
pub(crate) struct Incoming {
    dir: PathBuf,
    git_dir: PathBuf,
    /// Held while the store is open. The system releases it however the process ends.
    _lock: File,
}

/// Takes the lock file at `path`, or `None` while another open store holds it. Anybody may still read the file, as a
/// copy of the whole store does.
#[cfg(not(windows))]
fn try_lock(path: &Path) -> std::io::Result<Option<File>> {
    let lock = File::options().create(true).truncate(false).write(true).open(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

/// A lock taken with `LockFileEx` refuses reads of the file to every other handle, so the file is held open for
/// writing and shared only for reading and removal: a second writer is refused, a reader is not.
#[cfg(windows)]
fn try_lock(path: &Path) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt as _;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .open(path);
    match lock {
        Ok(lock) => Ok(Some(lock)),
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => Ok(None),
        Err(e) => Err(e),
    }
}

impl Incoming {
    /// Takes the first directory no other open store is using.
    pub(crate) fn take(root: &Path) -> Result<Self> {
        for n in 0.. {
            let dir = root.join("incoming").join(n.to_string());
            std::fs::create_dir_all(&dir).map_err(Error::io(dir.display()))?;
            let path = dir.join("lock");
            if let Some(lock) = try_lock(&path).map_err(Error::io(path.display()))? {
                let taken = Self { git_dir: dir.join("git"), dir, _lock: lock };
                taken.prepare(root).map_err(Error::io(taken.dir.display()))?;
                return Ok(taken);
            }
        }
        unreachable!("the numbers do not end")
    }

    /// The directory jj opens as its commit store.
    pub(crate) fn store_dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    fn prepare(&self, root: &Path) -> std::io::Result<()> {
        let objects = self.git_dir.join("objects");
        if holds_objects(&objects)? {
            let torn = root.join(TORN_DIR);
            std::fs::create_dir_all(&torn)?;
            std::fs::rename(&self.git_dir, free_name(&torn.join("incoming")))?;
        }
        std::fs::create_dir_all(objects.join("info"))?;
        // Without objects they name nothing.
        match std::fs::remove_dir_all(self.git_dir.join("refs")) {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => std::fs::create_dir_all(self.git_dir.join("refs"))?,
        }
        std::fs::write(self.git_dir.join("HEAD"), "ref: refs/heads/main\n")?;
        std::fs::write(self.git_dir.join("config"), "[core]\n\trepositoryformatversion = 0\n\tbare = true\n")?;
        // Relative, so a copied store reads its own objects.
        std::fs::write(objects.join("info/alternates"), format!("../../../../{BRIDGE_DIR}/objects\n"))?;
        std::fs::write(self.dir.join("git_target"), "git")?;
        link_dir(root, &self.dir.join("extra"))
    }
}

/// Whether anything is left that a writer did not publish.
fn holds_objects(objects: &Path) -> std::io::Result<bool> {
    let list = match std::fs::read_dir(objects) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        list => list?,
    };
    for entry in list {
        let entry = entry?;
        if entry.file_name().len() == 2 && std::fs::read_dir(entry.path())?.next().is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Makes `link` lead to jj's metadata tables in the store at `root`.
#[cfg(unix)]
fn link_dir(_root: &Path, link: &Path) -> std::io::Result<()> {
    match std::os::unix::fs::symlink("../../repo/store/extra", link) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// A junction, which needs no privilege but holds a full path, so it is made again where a store was moved.
#[cfg(windows)]
fn link_dir(root: &Path, link: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt as _;
    let target = std::path::absolute(root.join("repo/store/extra"))?;
    if link.canonicalize().ok() == Some(target.canonicalize()?) {
        return Ok(());
    }
    // A copy made by a tool that does not know junctions holds the tables copied in their place. That copy goes: the
    // tables themselves are in the store, and removing never follows a junction.
    match std::fs::remove_dir_all(link) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let line = format!("/d /c mklink /J \"{}\" \"{}\"", std::path::absolute(link)?.display(), target.display());
    let out = std::process::Command::new("cmd").raw_arg(line).output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(String::from_utf8_lossy(&out.stderr).into_owned()));
    }
    Ok(())
}
