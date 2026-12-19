//! macOS: `renameatx_np` with `RENAME_SWAP` and `RENAME_EXCL`, `clonefileat`, `F_FULLFSYNC` and birth times.

use std::ffi::CStr;
use std::io;

use super::{Dir, Fence, Time, check};

/// `CLONE_NOFOLLOW` from `<sys/clonefile.h>`: a link is cloned as a link, never followed.
const CLONE_NOFOLLOW: u32 = 0x0001;

pub fn exchange(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    rename(from_dir, from, to_dir, to, libc::RENAME_SWAP)
}

pub fn rename_no_replace(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    rename(from_dir, from, to_dir, to, libc::RENAME_EXCL)
}

fn rename(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr, flags: libc::c_uint) -> io::Result<()> {
    check(unsafe { libc::renameatx_np(from_dir.fd(), from.as_ptr(), to_dir.fd(), to.as_ptr(), flags) })
}

/// One `clonefileat`: a file, or a whole directory tree, cloned item by item.
pub fn clone(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    check(unsafe { libc::clonefileat(from_dir.fd(), from.as_ptr(), to_dir.fd(), to.as_ptr(), CLONE_NOFOLLOW) })
}

/// Every macOS file system loom can hold copies on records a birth time.
pub fn birth_at(dir: &Dir, name: &CStr) -> io::Result<Option<Time>> {
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    check(unsafe { libc::fstatat(dir.fd(), name.as_ptr(), &raw mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(Some(Time { sec: st.st_birthtime, nsec: st.st_birthtime_nsec }))
}

/// Flushes everything written before it to permanent storage, the drive's cache included, with `F_FULLFSYNC`. Where
/// the volume refuses that, as some network and external volumes do, a plain `fsync` is what is left.
pub fn fence(dir: &Dir) -> io::Result<Fence> {
    match check(unsafe { libc::fcntl(dir.fd(), libc::F_FULLFSYNC) }) {
        Ok(()) => Ok(Fence::Stable),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL | libc::ENOTTY)) => {
            dir.sync().map(|()| Fence::Buffers)
        }
        Err(e) => Err(e),
    }
}
