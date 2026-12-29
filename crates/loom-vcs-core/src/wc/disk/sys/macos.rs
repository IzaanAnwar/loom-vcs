//! macOS: `renameatx_np` with `RENAME_SWAP` and `RENAME_EXCL`, `clonefileat`, `F_FULLFSYNC` and birth times.

use std::ffi::CStr;
use std::io;

use super::{Dir, Fence, Stat, Time, check};

/// `CLONE_NOFOLLOW` from `<sys/clonefile.h>`: a link is cloned as a link, never followed.
const CLONE_NOFOLLOW: u32 = 0x0001;

/// This boot's id: the kernel's random id for the boot session.
pub fn boot_id() -> io::Result<Vec<u8>> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: the name is a NUL-terminated string, and `buf` and `len` describe a writable buffer.
    let got = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buf.as_mut_ptr().cast(),
            &raw mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if got != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf[..len].iter().copied().take_while(|b| *b != 0).collect())
}

/// `name` in `dir` without following a link, or `dir` itself when `itself`.
pub fn stat_at(dir: &Dir, name: &CStr, itself: bool) -> io::Result<Stat> {
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    if itself {
        check(unsafe { libc::fstat(dir.fd(), &raw mut st) })?;
    } else {
        check(unsafe { libc::fstatat(dir.fd(), name.as_ptr(), &raw mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    }
    Ok(Stat::from(&st))
}

pub fn exchange(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    rename(from_dir, from, to_dir, to, libc::RENAME_SWAP)
}

pub fn rename_no_replace(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    rename(from_dir, from, to_dir, to, libc::RENAME_EXCL)
}

fn rename(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr, flags: libc::c_uint) -> io::Result<()> {
    check(unsafe { libc::renameatx_np(from_dir.fd(), from.as_ptr(), to_dir.fd(), to.as_ptr(), flags) })
}

/// One `clonefileat` of a whole directory tree, cloned item by item.
pub fn clone_dir(from_dir: &Dir, from: &CStr, to_dir: &Dir, to: &CStr) -> io::Result<()> {
    check(unsafe { libc::clonefileat(from_dir.fd(), from.as_ptr(), to_dir.fd(), to.as_ptr(), CLONE_NOFOLLOW) })
}

/// Every macOS file system loom can hold copies on records a birth time.
pub fn birth_at(dir: &Dir, name: &CStr) -> io::Result<Option<Time>> {
    let mut st = unsafe { std::mem::zeroed::<libc::stat>() };
    check(unsafe { libc::fstatat(dir.fd(), name.as_ptr(), &raw mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(Some(Time { sec: st.st_birthtime, nsec: st.st_birthtime_nsec }))
}

/// `F_SETLEASE` and `F_GETLEASE` from `<sys/fcntl.h>`, which `libc` leaves out.
const F_SETLEASE: libc::c_int = 106;
const F_GETLEASE: libc::c_int = 107;

/// `F_SETLEASE_ARG`: the lease type, and how many opens of the file the caller itself holds, which the kernel does not
/// count as conflicting. A break arrives as a kqueue event, never as a signal.
fn lease_arg(lease: libc::c_short, own_opens: libc::c_int) -> libc::c_int {
    libc::c_int::from(lease) | (own_opens << 2)
}

pub fn take_write_lease(fd: libc::c_int) -> io::Result<bool> {
    match check(unsafe { libc::fcntl(fd, F_SETLEASE, lease_arg(libc::F_WRLCK, 1)) }) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn holds_write_lease(fd: libc::c_int) -> io::Result<bool> {
    let lease = unsafe { libc::fcntl(fd, F_GETLEASE) };
    if lease < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(lease == libc::c_int::from(libc::F_WRLCK))
}

/// `ACL_TYPE_EXTENDED` from `<sys/acl.h>`.
const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;

unsafe extern "C" {
    fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
    fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
}

/// Whether the file has an extended ACL. Any entry counts, since reading what each one grants buys nothing here.
pub fn has_extended_acl(fd: libc::c_int) -> io::Result<bool> {
    let acl = unsafe { acl_get_fd_np(fd, ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let e = io::Error::last_os_error();
        return if e.raw_os_error() == Some(libc::ENOENT) { Ok(false) } else { Err(e) };
    }
    unsafe { acl_free(acl) };
    Ok(true)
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

/// A plain `fsync`: the file's bytes reach the drive, and on APFS the volume's metadata with them, directory entries
/// included, so no directory needs one of its own. The drive's cache is flushed once for every file by `flush_volume`.
pub fn flush_file(file: &std::fs::File) -> io::Result<()> {
    check(unsafe { libc::fsync(std::os::fd::AsRawFd::as_raw_fd(file)) })
}

/// One `F_FULLFSYNC`, after each file's `fsync`.
pub fn flush_volume(dir: &Dir) -> io::Result<()> {
    fence(dir).map(drop)
}
