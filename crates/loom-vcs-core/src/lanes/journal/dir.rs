//! The journal's directory, opened for one step and locked: every file in it is reached through that handle, so a
//! directory moved, removed or made again while the step runs never sends it to another directory's files.
//!
//! On unix the lock is `flock` on the directory's own descriptor and every file is reached with `openat`, `renameat`
//! and `unlinkat`. Windows locks a file in the directory, and holds it and the directory open without
//! `FILE_SHARE_DELETE` for the whole step: neither can be removed or renamed while held, so the paths stay the
//! directory's.

use std::fs::File;
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::engine::store_git::locks;
use crate::fault::{Flushed, journal_flush};
use crate::{Error, Result};

/// What makes a write durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Flush {
    /// Nothing: the journal names the boot, so after a power cut it reads as `Unknown` whatever it lost.
    Nothing,
    /// A plain flush, which reaches the disk there, as a barrier does on macOS.
    Sync,
    /// A barrier: on macOS only that reaches the disk.
    Barrier,
}

/// The journal's directory, open, and locked once `lock` returns.
pub(super) struct Dir {
    path: PathBuf,
    handle: File,
    /// The file Windows locks, held without `FILE_SHARE_DELETE`.
    #[cfg(windows)]
    lock: File,
}

impl Dir {
    /// Opens the directory at `path`, refusing a link in its place. `ErrorKind::NotFound` when it is gone.
    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let handle = os::open_dir(path)?;
        #[cfg(windows)]
        let lock = os::open_lock(&path.join(os::LOCK))?;
        Ok(Self {
            path: path.to_path_buf(),
            handle,
            #[cfg(windows)]
            lock,
        })
    }

    /// Takes the lock by `until`, or returns `busy()`; with no `until`, waits as long as it takes.
    pub(super) fn lock(&self, until: Option<Instant>, busy: impl Fn() -> Error) -> Result<()> {
        #[cfg(windows)]
        let (file, path) = (&self.lock, self.path.join(os::LOCK));
        #[cfg(not(windows))]
        let (file, path) = (&self.handle, self.path.clone());
        locks::lock_until(file, true, &path, until, busy)
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }

    /// The file `name`, open to read and write; `None` when there is none.
    pub(super) fn open_file(&self, name: &str) -> Result<Option<File>> {
        match os::open_at(&self.handle, &self.path, name) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            file => file.map(Some).map_err(Error::io(self.path(name).display())),
        }
    }

    /// The whole of the file `name`; `None` when there is none.
    pub(super) fn read(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let Some(mut file) = self.open_file(name)? else { return Ok(None) };
        let mut bytes = vec![];
        file.read_to_end(&mut bytes).map_err(Error::io(self.path(name).display()))?;
        Ok(Some(bytes))
    }

    /// Writes `bytes` as the file `name`: into `tmp`, flushed as `flush` says, then renamed over `name`. The rename is
    /// durable only once the directory is flushed (`sync`).
    pub(super) fn replace(&self, name: &str, tmp: &str, bytes: &[u8], flush: Flush) -> Result<()> {
        let mut file = os::create_at(&self.handle, &self.path, tmp).map_err(Error::io(self.path(tmp).display()))?;
        file.write_all(bytes).map_err(Error::io(self.path(tmp).display()))?;
        self.sync_file(&file, tmp, flush)?;
        drop(file);
        os::rename_at(&self.handle, &self.path, tmp, name).map_err(Error::io(self.path(name).display()))
    }

    /// Removes the file `name`; one already gone is removed.
    pub(super) fn remove(&self, name: &str) -> Result<()> {
        match os::remove_at(&self.handle, &self.path, name) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            removed => removed.map_err(Error::io(self.path(name).display())),
        }
    }

    /// Flushes what was written to `file`, the file `name`.
    pub(super) fn sync_file(&self, file: &File, name: &str, flush: Flush) -> Result<()> {
        let path = self.path(name);
        match flush {
            Flush::Nothing => return Ok(()),
            Flush::Sync => os::sync(file).map_err(Error::io(path.display()))?,
            Flush::Barrier => os::sync(file).and_then(|()| os::barrier(file)).map_err(Error::io(path.display()))?,
        }
        journal_flush(Flushed::File, &path);
        journal_flush(Flushed::Barrier, &path);
        Ok(())
    }

    /// Flushes the directory's entries, so files renamed into it or removed from it stay so.
    pub(super) fn sync(&self, flush: Flush) -> Result<()> {
        flush_dir(&self.handle, &self.path, flush)
    }
}

/// Flushes the directory at `path`, or the nearest one above it that is there when it is gone, since a removal is an
/// entry of the directory it was removed from. It takes no lock, so a step that could not take one still flushes
/// what it removed.
pub(super) fn sync_path(path: &Path, flush: Flush) -> Result<()> {
    if flush == Flush::Nothing {
        return Ok(());
    }
    let mut at = path;
    loop {
        match os::open_any_dir(at) {
            Ok(handle) => return flush_dir(&handle, at, flush),
            Err(e) if e.kind() == ErrorKind::NotFound => match at.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => at = parent,
                _ => return Ok(()),
            },
            Err(e) => return Err(Error::io(at.display())(e)),
        }
    }
}

fn flush_dir(handle: &File, path: &Path, flush: Flush) -> Result<()> {
    match flush {
        Flush::Nothing => return Ok(()),
        Flush::Sync => os::sync_dir(handle, path),
        Flush::Barrier => os::sync_dir(handle, path).and_then(|()| os::barrier(handle)),
    }
    .map_err(Error::io(path.display()))?;
    journal_flush(Flushed::Dir, path);
    journal_flush(Flushed::Barrier, path);
    Ok(())
}

#[cfg(unix)]
mod os {
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    fn c_name(bytes: &[u8]) -> io::Result<CString> {
        CString::new(bytes).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    fn done(ret: libc::c_int) -> io::Result<libc::c_int> {
        if ret < 0 { Err(io::Error::last_os_error()) } else { Ok(ret) }
    }

    pub(super) fn open_dir(path: &Path) -> io::Result<File> {
        let path = c_name(path.as_os_str().as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: the path is NUL-terminated; the descriptor returned is owned by the `File` alone.
        let fd = done(unsafe { libc::open(path.as_ptr(), flags) })?;
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn open_in(dir: &File, name: &str, flags: libc::c_int) -> io::Result<File> {
        let name = c_name(name.as_bytes())?;
        let flags = flags | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mode: libc::c_uint = 0o644;
        // SAFETY: `dir` is an open directory, the name is NUL-terminated, and the descriptor returned is owned by the
        // `File` alone.
        let fd = done(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode) })?;
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub(super) fn open_at(dir: &File, _path: &Path, name: &str) -> io::Result<File> {
        open_in(dir, name, libc::O_RDWR)
    }

    pub(super) fn create_at(dir: &File, _path: &Path, name: &str) -> io::Result<File> {
        open_in(dir, name, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC)
    }

    pub(super) fn rename_at(dir: &File, _path: &Path, from: &str, to: &str) -> io::Result<()> {
        let (from, to) = (c_name(from.as_bytes())?, c_name(to.as_bytes())?);
        // SAFETY: `dir` is an open directory and both names are NUL-terminated.
        done(unsafe { libc::renameat(dir.as_raw_fd(), from.as_ptr(), dir.as_raw_fd(), to.as_ptr()) }).map(drop)
    }

    pub(super) fn remove_at(dir: &File, _path: &Path, name: &str) -> io::Result<()> {
        let name = c_name(name.as_bytes())?;
        // SAFETY: `dir` is an open directory and the name is NUL-terminated.
        done(unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) }).map(drop)
    }

    /// Plain `fsync`, not std's `sync_all`: on Apple targets that issues a full drive flush.
    pub(super) fn sync(file: &File) -> io::Result<()> {
        // SAFETY: the descriptor is open for the call.
        done(unsafe { libc::fsync(file.as_raw_fd()) }).map(drop)
    }

    pub(super) fn sync_dir(dir: &File, _path: &Path) -> io::Result<()> {
        sync(dir)
    }

    /// A directory, open to be flushed, following links: one above the journal's may be one.
    pub(super) fn open_any_dir(path: &Path) -> io::Result<File> {
        File::open(path)
    }

    #[cfg(target_vendor = "apple")]
    pub(super) fn barrier(file: &File) -> io::Result<()> {
        // SAFETY: the descriptor is open for the call.
        done(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) }).map(drop)
    }

    #[cfg(not(target_vendor = "apple"))]
    pub(super) fn barrier(_file: &File) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
mod os {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::path::Path;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    pub(super) const LOCK: &str = "journal.lock";

    /// No `FILE_SHARE_DELETE`: while the handle is open, what it names is neither removed nor renamed.
    const HELD: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

    /// Read access, so the handle's share mode counts: a handle with no access holds back nobody.
    pub(super) fn open_dir(path: &Path) -> io::Result<File> {
        let dir = OpenOptions::new()
            .read(true)
            .share_mode(HELD)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = dir.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a link in place of the journal's directory"));
        }
        if !meta.is_dir() {
            return Err(io::Error::from(io::ErrorKind::NotADirectory));
        }
        Ok(dir)
    }

    pub(super) fn open_lock(path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(HELD).open(path)
    }

    pub(super) fn open_at(_dir: &File, path: &Path, name: &str) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(path.join(name))
    }

    pub(super) fn create_at(_dir: &File, path: &Path, name: &str) -> io::Result<File> {
        File::create(path.join(name))
    }

    pub(super) fn rename_at(_dir: &File, path: &Path, from: &str, to: &str) -> io::Result<()> {
        std::fs::rename(path.join(from), path.join(to))
    }

    pub(super) fn remove_at(_dir: &File, path: &Path, name: &str) -> io::Result<()> {
        std::fs::remove_file(path.join(name))
    }

    pub(super) fn sync(file: &File) -> io::Result<()> {
        file.sync_all()
    }

    /// Windows flushes a directory only through a handle open for writing; the held one is open for reading.
    pub(super) fn sync_dir(_dir: &File, path: &Path) -> io::Result<()> {
        OpenOptions::new().write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)?.sync_all()
    }

    pub(super) fn open_any_dir(path: &Path) -> io::Result<File> {
        OpenOptions::new().read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(path)
    }

    pub(super) fn barrier(_file: &File) -> io::Result<()> {
        Ok(())
    }
}
