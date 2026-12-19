//! Linux: `renameat2` with `RENAME_EXCHANGE` and `RENAME_NOREPLACE`, `FICLONE` per file and `statx` birth times.

use std::ffi::CStr;
use std::io;
use std::os::fd::AsRawFd;

use super::{Dir, Fence, Kind, Time, check};

pub fn exchange(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    rename(from_dir, from, to_dir, to, libc::RENAME_EXCHANGE)
}

pub fn rename_no_replace(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    rename(from_dir, from, to_dir, to, libc::RENAME_NOREPLACE)
}

fn rename(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr, flags: libc::c_uint) -> io::Result<()> {
    check(unsafe { libc::renameat2(from_dir.fd(), from.as_ptr(), to_dir.fd(), to.as_ptr(), flags) })
}

/// `FICLONE` of one regular file into a new file. Linux has no directory clone; a link is never cloned.
pub fn clone(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    match from_dir.stat_at(from)? {
        Some(stat) if stat.kind == Kind::File => {}
        _ => return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
    }
    let source = from_dir.open_file_at(from)?;
    let target = to_dir.create_file_at(to, &[], 0o600)?;
    if let Err(e) = check(unsafe { libc::ioctl(target.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) }) {
        let _ = to_dir.unlink_at(to);
        return Err(e);
    }
    let mode = source.metadata()?.permissions();
    target.set_permissions(mode)?;
    Ok(())
}

/// `None` on a file system that does not report a birth time to `statx`: an inode number alone may be reused.
pub fn birth_at(dir: &Dir, name: &CStr) -> io::Result<Option<Time>> {
    let mut stx = unsafe { std::mem::zeroed::<libc::statx>() };
    let flags = libc::AT_SYMLINK_NOFOLLOW | libc::AT_STATX_DONT_SYNC;
    check(unsafe { libc::statx(dir.fd(), name.as_ptr(), flags, libc::STATX_BTIME, &raw mut stx) })?;
    if stx.stx_mask & libc::STATX_BTIME == 0 {
        return Ok(None);
    }
    Ok(Some(Time { sec: stx.stx_btime.tv_sec, nsec: i64::from(stx.stx_btime.tv_nsec) }))
}

/// A directory's `fsync` reaches permanent storage on Linux, the drive's cache included.
pub fn fence(dir: &Dir) -> io::Result<Fence> {
    dir.sync().map(|()| Fence::Stable)
}
