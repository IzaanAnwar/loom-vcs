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
    sync_dir(dir)?;
    barrier(dir)
}

/// Flushes every file and directory under `root`.
pub(crate) fn sync_tree(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root).map_err(Error::io(root.display()))? {
        let entry = entry.map_err(Error::io(root.display()))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(Error::io(path.display()))?;
        if kind.is_dir() {
            sync_tree(&path)?;
        } else if kind.is_file() {
            File::open(&path).and_then(|file| file.sync_all()).map_err(Error::io(path.display()))?;
        }
    }
    sync_dir(root)
}
