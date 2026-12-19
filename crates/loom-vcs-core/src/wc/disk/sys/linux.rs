//! Linux: `renameat2` with `RENAME_EXCHANGE` and `RENAME_NOREPLACE`, `statx` birth times and `syncfs`.

use std::ffi::CStr;
use std::io;

use super::{Dir, Fence, Time, check};

/// This boot's id: the kernel's random id for the boot.
pub fn boot_id() -> io::Result<Vec<u8>> {
    Ok(std::fs::read("/proc/sys/kernel/random/boot_id")?.trim_ascii().to_vec())
}

pub fn exchange(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    rename(from_dir, from, to_dir, to, libc::RENAME_EXCHANGE)
}

pub fn rename_no_replace(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    rename(from_dir, from, to_dir, to, libc::RENAME_NOREPLACE)
}

fn rename(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr, flags: libc::c_uint) -> io::Result<()> {
    check(unsafe { libc::renameat2(from_dir.fd(), from.as_ptr(), to_dir.fd(), to.as_ptr(), flags) })
}

/// Linux has no directory clone.
pub fn clone_dir(_: &Dir, _: &CStr, _: &Dir, _: &CStr) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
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

/// Nothing: `flush_volume` writes every dirty buffer of the volume in one journal commit, where a flush per file would
/// commit the journal once per file.
pub fn flush_file(_: &std::fs::File) -> io::Result<()> {
    Ok(())
}

/// One `syncfs`: every file and directory written on the volume, and the drive's cache where the volume uses barriers.
pub fn flush_volume(dir: &Dir) -> io::Result<()> {
    check(unsafe { libc::syncfs(dir.fd()) })
}
