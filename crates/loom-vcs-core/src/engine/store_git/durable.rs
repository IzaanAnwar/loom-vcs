//! Making writes survive a power cut.
//!
//! jj and gix write objects, operation files and metadata without flushing directory entries, and gix does not
//! flush object contents at all. The store therefore tracks every path written during a transaction and flushes
//! them, then their directories, before the operation that refers to them becomes visible.
//!
//! On Apple storage `fsync` only hands data to the drive, which may still lose it; `F_FULLFSYNC` empties the drive's
//! cache for the whole device. So each file and directory gets a plain `fsync`, and one barrier (`F_FULLFSYNC`)
//! then makes all of them durable at once. On Linux `fsync` already reaches stable storage and the barrier is free.

use std::collections::BTreeSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::error::{Error, Result};
use crate::fault::{Flushed, journal_flush, kill_point};

#[cfg(unix)]
fn fsync(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // Plain fsync, not std's `sync_all`: on Apple targets that issues a full drive flush per file.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(not(unix))]
fn fsync(file: &File) -> std::io::Result<()> {
    file.sync_all()
}

/// Flushes one file's contents.
pub(crate) fn sync_file(path: &Path) -> Result<()> {
    let file = File::open(path).map_err(Error::io(path.display()))?;
    fsync(&file).map_err(Error::io(path.display()))?;
    journal_flush(Flushed::File, path);
    Ok(())
}

/// Flushes a directory's entries, so files created or removed in it stay created or removed.
pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let dir = File::open(path).map_err(Error::io(path.display()))?;
        fsync(&dir).map_err(Error::io(path.display()))?;
    }
    journal_flush(Flushed::Dir, path);
    Ok(())
}

/// Makes everything flushed so far durable.
pub(crate) fn barrier(any_path_on_volume: &Path) -> Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd as _;
        let file = File::open(any_path_on_volume).map_err(Error::io(any_path_on_volume.display()))?;
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } != 0 {
            return Err(Error::io(any_path_on_volume.display())(std::io::Error::last_os_error()));
        }
    }
    journal_flush(Flushed::Barrier, any_path_on_volume);
    Ok(())
}

/// Paths written since the last flush. Shared by everything in the store that writes on a transaction's behalf.
#[derive(Debug, Default)]
pub(crate) struct Pending {
    inner: Mutex<PendingSet>,
}

#[derive(Debug, Default)]
struct PendingSet {
    files: BTreeSet<PathBuf>,
    dirs: BTreeSet<PathBuf>,
}

impl Pending {
    /// Records a file that was created or rewritten; its directory is flushed too.
    pub(crate) fn file(&self, path: PathBuf) {
        let mut set = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = path.parent() {
            set.dirs.insert(dir.to_path_buf());
        }
        set.files.insert(path);
    }

    /// Records a directory whose entries changed.
    pub(crate) fn dir(&self, path: PathBuf) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).dirs.insert(path);
    }

    /// Records a file that may sit in directories created along with it: its directory and every directory up to
    /// and including `top` are flushed too, so a new directory's own entry in its parent is never lost.
    pub(crate) fn file_in_tree(&self, path: PathBuf, top: &Path) {
        let mut set = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut dir = path.parent();
        while let Some(d) = dir {
            set.dirs.insert(d.to_path_buf());
            if d == top || !d.starts_with(top) {
                break;
            }
            dir = d.parent();
        }
        set.files.insert(path);
    }

    /// Flushes every recorded file, then every recorded directory, and leaves them unrecorded. Files that no longer
    /// exist were replaced by a later write of the same content elsewhere (a pack), and are skipped. Does not issue
    /// the barrier: the caller decides when everything flushed must be durable.
    pub(crate) fn flush(&self) -> Result<()> {
        let set = std::mem::take(&mut *self.inner.lock().unwrap_or_else(|e| e.into_inner()));
        for file in &set.files {
            match sync_file(file) {
                Ok(()) => {}
                Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    self.restore(set);
                    return Err(e);
                }
            }
        }
        for dir in &set.dirs {
            if let Err(e) = sync_dir(dir) {
                self.restore(set);
                return Err(e);
            }
        }
        Ok(())
    }

    fn restore(&self, set: PendingSet) {
        let mut now = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        now.files.extend(set.files);
        now.dirs.extend(set.dirs);
    }
}

/// Writes a file so that, after a crash or power cut, it holds either its old content or all of the new one.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let dir = path.parent().ok_or_else(|| Error::Refused(format!("{} has no directory", path.display())))?;
    let tmp = dir.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
    {
        let mut f = File::create(&tmp).map_err(Error::io(tmp.display()))?;
        f.write_all(bytes).map_err(Error::io(tmp.display()))?;
    }
    sync_file(&tmp)?;
    kill_point("write_atomic.rename.before");
    std::fs::rename(&tmp, path).map_err(Error::io(path.display()))?;
    // The data flushed above now lives under its final name.
    journal_flush(Flushed::File, path);
    sync_dir(dir)?;
    barrier(dir)
}

/// Flushes a git ref of `git_dir` (its loose file, or `packed-refs` once packed) and every directory from the ref's
/// own up to `git_dir`, so a ref whose directories were created with it survives a power cut. Issues no barrier.
pub(crate) fn sync_ref(git_dir: &Path, name: &str) -> Result<()> {
    let loose = git_dir.join(name);
    if loose.is_file() {
        sync_file(&loose)?;
    } else if git_dir.join("packed-refs").is_file() {
        sync_file(&git_dir.join("packed-refs"))?;
    }
    let mut dir = loose.parent();
    while let Some(d) = dir {
        if d.is_dir() {
            sync_dir(d)?;
        }
        if d == git_dir || !d.starts_with(git_dir) {
            break;
        }
        dir = d.parent();
    }
    Ok(())
}

/// The pack files (packs, indexes and their companions) in `git_dir`.
pub(crate) fn pack_files(git_dir: &Path) -> BTreeSet<PathBuf> {
    std::fs::read_dir(git_dir.join("objects/pack"))
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| !is_temp(p)).collect())
        .unwrap_or_default()
}

fn is_temp(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("tmp"))
}

/// Records every pack file that is in `git_dir` now but not in `before`, with the pack directory.
pub(crate) fn track_new_packs(git_dir: &Path, before: &BTreeSet<PathBuf>, pending: &Pending) {
    for path in pack_files(git_dir).difference(before) {
        pending.file(path.clone());
    }
    pending.dir(git_dir.join("objects/pack"));
    pending.dir(git_dir.join("objects"));
}

/// Flushes every object of `git_dir`: each loose object and its fan-out directory, and each pack file. Used before a
/// write that makes existing objects reachable from somewhere new, when it cannot know which of them a crashed
/// writer left unflushed. Issues no barrier.
pub(crate) fn sync_objects(git_dir: &Path) -> Result<()> {
    let objects = git_dir.join("objects");
    let Ok(entries) = std::fs::read_dir(&objects) else { return Ok(()) };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        let fanout = name.len() == 2 && name.to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_hexdigit()));
        if !(fanout || name == "pack") || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        for file in std::fs::read_dir(entry.path()).map_err(Error::io(entry.path().display()))? {
            let file = file.map_err(Error::io(entry.path().display()))?;
            if file.file_type().is_ok_and(|t| t.is_file()) && !is_temp(&file.path()) {
                sync_file(&file.path())?;
            }
        }
        sync_dir(&entry.path())?;
    }
    sync_dir(&objects)
}

/// Flushes every file and directory under `root`, then `root`'s own entry in its parent. Issues no barrier.
pub(crate) fn sync_tree(root: &Path) -> Result<()> {
    fn walk(dir: &Path) -> Result<()> {
        for entry in std::fs::read_dir(dir).map_err(Error::io(dir.display()))? {
            let entry = entry.map_err(Error::io(dir.display()))?;
            let kind = entry.file_type().map_err(Error::io(entry.path().display()))?;
            if kind.is_dir() {
                walk(&entry.path())?;
            } else if kind.is_file() {
                sync_file(&entry.path())?;
            }
        }
        sync_dir(dir)
    }
    walk(root)?;
    if let Some(parent) = root.parent().filter(|p| !p.as_os_str().is_empty()) {
        sync_dir(parent)?;
    }
    Ok(())
}
