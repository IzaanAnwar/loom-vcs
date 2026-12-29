//! The system calls the directory backend makes, always relative to a held directory handle and never through a link,
//! so a writer that swaps a directory for a link cannot send loom outside the tree it means.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod stat;

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;
pub use self::stat::{Kind, Stat, Time};
use crate::{Error, Result};

/// This boot's id, read once; `None` where the kernel does not give one.
pub fn boot_id() -> Option<&'static [u8]> {
    static BOOT: std::sync::OnceLock<Option<Vec<u8>>> = std::sync::OnceLock::new();
    BOOT.get_or_init(|| platform::boot_id().ok().filter(|id| !id.is_empty())).as_deref()
}

/// An open directory: every path loom touches is a name inside one of these.
#[derive(Debug)]
pub struct Dir(OwnedFd);

const DIR_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

impl AsRawFd for Dir {
    fn as_raw_fd(&self) -> libc::c_int {
        self.0.as_raw_fd()
    }
}

impl AsFd for Dir {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl Dir {
    /// Opens an absolute directory path. Only the last component is protected from links: callers open their roots
    /// (the store, the copies' parent) this way and everything below through `open_at`.
    pub fn open(path: &Path) -> Result<Dir> {
        let c = cstring(path.as_os_str().as_encoded_bytes())?;
        let fd = unsafe { libc::open(c.as_ptr(), DIR_FLAGS) };
        owned(fd).map(Dir).map_err(Error::io(format!("open {}", path.display())))
    }

    /// Opens the directory `name` inside this one, refusing a link.
    pub fn open_at(&self, name: &CStr) -> io::Result<Dir> {
        owned(unsafe { libc::openat(self.fd(), name.as_ptr(), DIR_FLAGS) }).map(Dir)
    }

    /// Opens each component of a `/`-separated relative path in turn, refusing links, and returns the last
    /// directory and the final name. `None` when a component is missing or is not a directory.
    pub fn parent_of(&self, rel: &str) -> io::Result<Option<(Dir, CString)>> {
        let mut names = rel.split('/').map(|n| cstring(n.as_bytes()).map_err(|e| io::Error::other(e.to_string())));
        let mut leaf = names.next().transpose()?.ok_or_else(|| io::Error::other("an empty path"))?;
        let mut dir = self.try_clone()?;
        for name in names {
            match dir.open_at(&leaf) {
                Ok(next) => dir = next,
                Err(e) if is_missing(&e) => return Ok(None),
                Err(e) => return Err(e),
            }
            leaf = name?;
        }
        Ok(Some((dir, leaf)))
    }

    pub fn try_clone(&self) -> io::Result<Dir> {
        Ok(Dir(self.0.try_clone()?))
    }

    pub fn fd(&self) -> libc::c_int {
        self.0.as_raw_fd()
    }

    pub fn stat(&self) -> io::Result<Stat> {
        platform::stat_at(self, c"", true)
    }

    /// The user that owns this directory.
    pub fn owner(&self) -> io::Result<libc::uid_t> {
        let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
        check(unsafe { libc::fstat(self.fd(), &raw mut st) })?;
        Ok(st.st_uid)
    }

    /// What `name` is, without following a link. `None` when nothing is there.
    pub fn stat_at(&self, name: &CStr) -> io::Result<Option<Stat>> {
        match platform::stat_at(self, name, false) {
            Ok(stat) => Ok(Some(stat)),
            Err(e) if is_missing(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Makes the directory `name`. `false` when something is already there.
    pub fn mkdir_at(&self, name: &CStr, mode: libc::mode_t) -> io::Result<bool> {
        match check(unsafe { libc::mkdirat(self.fd(), name.as_ptr(), mode) }) {
            Ok(()) => Ok(true),
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The names in this directory, without `.` and `..`.
    pub fn names(&self) -> io::Result<Vec<CString>> {
        let fd = owned(unsafe { libc::openat(self.fd(), c".".as_ptr(), DIR_FLAGS) })?;
        let stream = unsafe { libc::fdopendir(fd.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        std::mem::forget(fd);
        let mut names = vec![];
        let result = loop {
            set_errno(0);
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                let errno = io::Error::last_os_error();
                break if errno.raw_os_error() == Some(0) { Ok(()) } else { Err(errno) };
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name != c"." && name != c".." {
                names.push(name.to_owned());
            }
        };
        unsafe { libc::closedir(stream) };
        result.map(|()| names)
    }

    /// Opens the regular file `name` for reading, refusing a link.
    pub fn open_file_at(&self, name: &CStr) -> io::Result<std::fs::File> {
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;
        owned(unsafe { libc::openat(self.fd(), name.as_ptr(), flags) }).map(std::fs::File::from)
    }

    /// Creates the empty file `name`, which must not exist, open only for reading.
    pub fn create_empty_at(&self, name: &CStr, mode: libc::mode_t) -> io::Result<std::fs::File> {
        let flags =
            libc::O_RDONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
        owned(unsafe { libc::openat(self.fd(), name.as_ptr(), flags, libc::c_uint::from(mode)) })
            .map(std::fs::File::from)
    }

    /// Creates the file `name`, which must not exist, holding `bytes`.
    pub fn create_file_at(&self, name: &CStr, bytes: &[u8], mode: libc::mode_t) -> io::Result<std::fs::File> {
        use std::io::Write;
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mut file = owned(unsafe { libc::openat(self.fd(), name.as_ptr(), flags, libc::c_uint::from(mode)) })
            .map(std::fs::File::from)?;
        file.write_all(bytes)?;
        check(unsafe { libc::fchmod(file.as_raw_fd(), mode) })?;
        Ok(file)
    }

    /// Opens the regular file `name` emptied for writing, made if missing, refusing a link.
    pub fn truncate_at(&self, name: &CStr, mode: libc::mode_t) -> io::Result<std::fs::File> {
        let flags = libc::O_WRONLY | libc::O_TRUNC | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        owned(unsafe { libc::openat(self.fd(), name.as_ptr(), flags, libc::c_uint::from(mode)) })
            .map(std::fs::File::from)
    }

    /// Opens the regular file `name` for appending, made if missing, refusing a link.
    pub fn append_at(&self, name: &CStr, mode: libc::mode_t) -> io::Result<std::fs::File> {
        let flags = libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        owned(unsafe { libc::openat(self.fd(), name.as_ptr(), flags, libc::c_uint::from(mode)) })
            .map(std::fs::File::from)
    }

    pub fn symlink_at(&self, target: &[u8], name: &CStr) -> io::Result<()> {
        let target = cstring(target).map_err(|e| io::Error::other(e.to_string()))?;
        check(unsafe { libc::symlinkat(target.as_ptr(), self.fd(), name.as_ptr()) })
    }

    pub fn read_link_at(&self, name: &CStr) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
        let n = unsafe { libc::readlinkat(self.fd(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(n as usize);
        Ok(buf)
    }

    pub fn unlink_at(&self, name: &CStr) -> io::Result<()> {
        check(unsafe { libc::unlinkat(self.fd(), name.as_ptr(), 0) })
    }

    pub fn rmdir_at(&self, name: &CStr) -> io::Result<()> {
        check(unsafe { libc::unlinkat(self.fd(), name.as_ptr(), libc::AT_REMOVEDIR) })
    }

    /// Sets the modification time of `name`, never through a link; the access time is left as it is.
    pub fn set_mtime_at(&self, name: &CStr, mtime: Time) -> io::Result<()> {
        let times = [
            libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
            libc::timespec { tv_sec: mtime.sec, tv_nsec: mtime.nsec },
        ];
        check(unsafe { libc::utimensat(self.fd(), name.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW) })
    }

    /// Flushes this directory's entries.
    pub fn sync(&self) -> io::Result<()> {
        check(unsafe { libc::fsync(self.fd()) })
    }

    /// Exchanges `from` in this directory with `to` in `dir`, atomically. Both must exist.
    pub fn exchange(&self, from: &CStr, dir: &Dir, to: &CStr) -> io::Result<()> {
        #[cfg(test)]
        if NO_EXCHANGE.get() {
            return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
        }
        platform::exchange(self, from, dir, to)
    }

    /// Renames `from` in this directory to `to` in `dir`, failing if anything is at `to`.
    pub fn rename_no_replace(&self, from: &CStr, dir: &Dir, to: &CStr) -> io::Result<()> {
        platform::rename_no_replace(self, from, dir, to)
    }

    /// Clones the directory tree `from` here to `to` in `dir`, sharing its blocks. Fails where the volume cannot
    /// clone a directory, which is everywhere but APFS.
    pub fn clone_dir_to(&self, from: &CStr, dir: &Dir, to: &CStr) -> io::Result<()> {
        platform::clone_dir(self, from, dir, to)
    }

    /// When `name` was made, without following a link: with the inode number it names one directory for its whole
    /// life, across renames and reboots. `None` where the file system does not record it.
    pub fn birth_at(&self, name: &CStr) -> io::Result<Option<Time>> {
        platform::birth_at(self, name)
    }
}

/// Takes an exclusive `flock` on `name` in `dir`, made if missing, without waiting; `None` when another open file
/// description holds it. The lock goes when the returned file closes, including when its process dies.
pub fn try_lock(dir: &Dir, name: &CStr) -> io::Result<Option<std::fs::File>> {
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let file =
        std::fs::File::from(owned(unsafe { libc::openat(dir.fd(), name.as_ptr(), flags, 0o600 as libc::c_uint) })?);
    if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::EWOULDBLOCK) { Ok(None) } else { Err(e) }
}

/// Renames `from` to `to` in one directory, replacing `to`. Only for loom's own files.
pub fn rename_at(dir: &Dir, from: &CStr, to: &CStr) -> io::Result<()> {
    check(unsafe { libc::renameat(dir.fd(), from.as_ptr(), dir.fd(), to.as_ptr()) })
}

/// How far a fence reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fence {
    /// Permanent storage, the drive's cache included.
    Stable,
    /// The system's buffers only: the volume refused the drive-cache flush, so a power cut may still lose what the
    /// drive held.
    Buffers,
}

/// Makes everything written before it under `dir`'s volume durable before anything after it.
pub fn fence(dir: &Dir) -> io::Result<()> {
    platform::fence(dir).map(drop)
}

/// Fences as `fence` does, and says how far the fence reached.
pub fn fence_reach(dir: &Dir) -> io::Result<Fence> {
    platform::fence(dir)
}

/// Starts making a file's written bytes durable, ahead of the `flush_volume` that finishes it.
pub fn flush_file(file: &std::fs::File) -> io::Result<()> {
    platform::flush_file(file)
}

/// Makes everything written to `dir`'s volume before it durable, the drive's cache included where the volume allows:
/// the one barrier a build waits on, after a `flush_file` of each file it wrote.
pub fn flush_volume(dir: &Dir) -> io::Result<()> {
    platform::flush_volume(dir)
}

/// Takes a write lease on `file`, which the kernel grants only while no other open file description has the file, a
/// writable mapping whose descriptor was closed included. `false` when it is refused; an error where the volume or the
/// kernel gives no leases.
pub fn take_write_lease(file: &std::fs::File) -> io::Result<bool> {
    platform::take_write_lease(file.as_raw_fd())
}

/// Whether `file` still holds the write lease it took: an open by anyone else starts a break that gives it up.
pub fn holds_write_lease(file: &std::fs::File) -> io::Result<bool> {
    platform::holds_write_lease(file.as_raw_fd())
}

/// Whether a user other than the file's owner may write it: its group or other write bits, or an extended ACL, which
/// can grant a write its bits do not show.
#[cfg(target_os = "macos")]
pub fn others_may_write(file: &std::fs::File) -> io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    let mode = file.metadata()?.permissions().mode();
    Ok(mode & 0o022 != 0 || platform::has_extended_acl(file.as_raw_fd())?)
}

/// Raises the soft limit on open descriptors to the hard one: a walk holds one per level, and macOS starts at 256.
pub fn raise_descriptor_limit() {
    let mut limit = unsafe { std::mem::zeroed::<libc::rlimit>() };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } == 0 && limit.rlim_cur < limit.rlim_max {
        let raised = libc::rlimit { rlim_cur: limit.rlim_max.min(1 << 20), rlim_max: limit.rlim_max };
        // A limit that cannot be raised leaves walks to meet `EMFILE`, which they report.
        let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const raised) };
    }
}

/// Fills `buf` from the system's random source.
pub fn random(buf: &mut [u8]) -> Result<()> {
    for chunk in buf.chunks_mut(256) {
        check(unsafe { libc::getentropy(chunk.as_mut_ptr().cast(), chunk.len()) }).map_err(Error::io("getentropy"))?;
    }
    Ok(())
}

pub fn cstring(bytes: &[u8]) -> Result<CString> {
    CString::new(bytes).map_err(|_| Error::Refused(format!("{:?} holds a NUL byte", String::from_utf8_lossy(bytes))))
}

#[cfg(test)]
thread_local! {
    static NO_EXCHANGE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` on a volume that cannot exchange two names, as HFS+ cannot, on this thread.
#[cfg(test)]
pub fn without_exchange<T>(f: impl FnOnce() -> T) -> T {
    NO_EXCHANGE.set(true);
    let out = f();
    NO_EXCHANGE.set(false);
    out
}

pub fn is_missing(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))
}

/// Whether an open or a link-refusing lookup failed because the entry is a link or not a directory.
pub fn is_link_or_not_dir(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR | libc::EMLINK))
}

fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
    if fd < 0 { Err(io::Error::last_os_error()) } else { Ok(unsafe { OwnedFd::from_raw_fd(fd) }) }
}

fn check(rc: libc::c_int) -> io::Result<()> {
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Clears `errno` before a call that can fail without returning an error, so its value after says whether it did.
#[cfg(target_os = "macos")]
pub fn clear_errno() {
    set_errno(0);
}

fn set_errno(value: libc::c_int) {
    #[cfg(target_os = "macos")]
    unsafe {
        *libc::__error() = value;
    }
    #[cfg(target_os = "linux")]
    unsafe {
        *libc::__errno_location() = value;
    }
}
