//! Linux: `renameat2` with `RENAME_EXCHANGE` and `RENAME_NOREPLACE`, `statx` birth times and `syncfs`.

use std::ffi::CStr;
use std::io;

use super::stat::kind_of;
use super::{Dir, Fence, Stat, Time, check, owned};

/// This boot's id: the kernel's random id for the boot.
pub fn boot_id() -> io::Result<Vec<u8>> {
    Ok(std::fs::read("/proc/sys/kernel/random/boot_id")?.trim_ascii().to_vec())
}

/// `name` in `dir` without following a link, or `dir` itself when `itself`, with its mount id: the one `statx` reports,
/// or on a kernel whose `statx` has none, the one its file handle comes with, or the one `/proc/self/fdinfo` gives for
/// a descriptor of it. The device cannot stand in for it, since a bind mount shares its device.
pub fn stat_at(dir: &Dir, name: &CStr, itself: bool) -> io::Result<Stat> {
    let mut stx = unsafe { std::mem::zeroed::<libc::statx>() };
    let flags = libc::AT_SYMLINK_NOFOLLOW | if itself { libc::AT_EMPTY_PATH } else { 0 };
    let mask = libc::STATX_BASIC_STATS | libc::STATX_MNT_ID;
    check(unsafe { libc::statx(dir.fd(), name.as_ptr(), flags, mask, &raw mut stx) })?;
    let dev = libc::makedev(stx.stx_dev_major, stx.stx_dev_minor);
    let time = |t: libc::statx_timestamp| Time { sec: t.tv_sec, nsec: i64::from(t.tv_nsec) };
    Ok(Stat {
        kind: kind_of(libc::mode_t::from(stx.stx_mode)),
        mode: u32::from(stx.stx_mode) & 0o7777,
        size: stx.stx_size,
        ino: stx.stx_ino,
        dev,
        mount: if stx.stx_mask & libc::STATX_MNT_ID != 0 {
            stx.stx_mnt_id
        } else {
            older_kernel_mount_id(dir, name, itself)?
        },
        mtime: time(stx.stx_mtime),
        ctime: time(stx.stx_ctime),
        blocks: stx.stx_blocks,
        nlink: u64::from(stx.stx_nlink),
    })
}

/// The mount id on a kernel whose `statx` has none (before 5.8): from the entry's file handle, or where the file system
/// gives no handle, as some FUSE and overlay mounts do not, from `/proc/self/fdinfo`, which costs an open more.
fn older_kernel_mount_id(dir: &Dir, name: &CStr, itself: bool) -> io::Result<u64> {
    handle_mount_id(dir, name, itself).or_else(|handle| {
        fdinfo_mount_id(dir, name, itself).map_err(|fdinfo| {
            let why = "this kernel's statx gives no mount id, the file system gives no file handle to read one from, \
                       and /proc/self/fdinfo gives none";
            io::Error::new(fdinfo.kind(), format!("{why}: {handle}; {fdinfo}"))
        })
    })
}

/// The mount id the kernel returns with an entry's file handle, the same id `statx` and `/proc/self/mountinfo` give.
fn handle_mount_id(dir: &Dir, name: &CStr, itself: bool) -> io::Result<u64> {
    #[repr(C)]
    struct Handle {
        head: libc::file_handle,
        bytes: [u8; libc::MAX_HANDLE_SZ as usize],
    }
    let head = libc::file_handle { handle_bytes: libc::MAX_HANDLE_SZ as libc::c_uint, handle_type: 0, f_handle: [] };
    let mut handle = Handle { head, bytes: [0; libc::MAX_HANDLE_SZ as usize] };
    let mut mount: libc::c_int = 0;
    let flags = if itself { libc::AT_EMPTY_PATH } else { 0 };
    // SAFETY: `handle` has room for the largest handle the kernel writes, which `handle_bytes` tells it.
    let got = unsafe { libc::name_to_handle_at(dir.fd(), name.as_ptr(), &raw mut handle.head, &raw mut mount, flags) };
    check(got)?;
    Ok(mount as u64)
}

/// The mount id `/proc/self/fdinfo` gives for a descriptor of the entry, on any file system since Linux 3.15.
fn fdinfo_mount_id(dir: &Dir, name: &CStr, itself: bool) -> io::Result<u64> {
    let path = if itself {
        None
    } else {
        let flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        Some(owned(unsafe { libc::openat(dir.fd(), name.as_ptr(), flags) })?)
    };
    let fd = path.as_ref().map_or(dir.fd(), std::os::fd::AsRawFd::as_raw_fd);
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?;
    mount_id_in(&info).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no mnt_id line"))
}

fn mount_id_in(fdinfo: &str) -> Option<u64> {
    fdinfo.lines().find_map(|line| line.strip_prefix("mnt_id:")).and_then(|id| id.trim().parse().ok())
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

/// `F_SETSIG` from `<fcntl.h>`, which `libc` leaves out for glibc.
const F_SETSIG: libc::c_int = 10;

/// Asks for `SIGURG` when a break starts, before taking the lease: its default action is to ignore it, where `SIGIO`'s
/// ends the process, so another process opening the file never kills loom or a program that embeds it.
pub fn take_write_lease(fd: libc::c_int) -> io::Result<bool> {
    check(unsafe { libc::fcntl(fd, F_SETSIG, libc::SIGURG) })?;
    match check(unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK) }) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => Ok(false),
        Err(e) => Err(e),
    }
}

/// A break in progress reports the lease it is breaking to, so only an unbroken write lease reads as held.
pub fn holds_write_lease(fd: libc::c_int) -> io::Result<bool> {
    let lease = unsafe { libc::fcntl(fd, libc::F_GETLEASE) };
    if lease < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(lease == libc::F_WRLCK)
}

/// Linux ACLs are POSIX ACLs, whose grants show in the mode's group bits.
pub fn has_extended_acl(_: libc::c_int) -> io::Result<bool> {
    Ok(false)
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    /// The mount id `/proc/self/mountinfo` gives the deepest mount holding `path`.
    fn mount_holding(path: &Path) -> u64 {
        let info = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        let mounts = info.lines().filter_map(|line| {
            let fields: Vec<&str> = line.split(' ').collect();
            Some((fields.first()?.parse::<u64>().ok()?, PathBuf::from(fields.get(4)?.replace("\\040", " "))))
        });
        let holding = mounts.filter(|(_, at)| path.starts_with(at));
        holding.max_by_key(|(_, at)| at.as_os_str().len()).expect("a mount holds every path").0
    }

    #[test]
    fn an_entry_is_reached_through_the_mount_id_the_kernel_names_not_its_device() {
        let scratch = tempfile::tempdir().unwrap();
        std::fs::create_dir(scratch.path().join("d")).unwrap();
        let path = std::fs::canonicalize(scratch.path()).unwrap();
        let dir = Dir::open(&path).unwrap();
        let here = dir.stat().unwrap();
        assert_eq!(here.mount, mount_holding(&path), "the mount id, which a bind mount does not share");
        assert_eq!(dir.stat_at(c"d").unwrap().unwrap().mount, here.mount);
        let proc = Dir::open(Path::new("/proc")).unwrap().stat().unwrap();
        assert_eq!(proc.mount, mount_holding(Path::new("/proc")));
        assert_ne!(proc.mount, here.mount);
    }

    #[test]
    fn a_file_handle_comes_with_the_mount_id_statx_reports() {
        let scratch = tempfile::tempdir().unwrap();
        std::fs::create_dir(scratch.path().join("d")).unwrap();
        std::fs::write(scratch.path().join("f"), b"f").unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        for (name, itself) in [(c"", true), (c"d", false), (c"f", false)] {
            let from_statx = stat_at(&dir, name, itself).unwrap().mount;
            assert_eq!(handle_mount_id(&dir, name, itself).unwrap(), from_statx, "{name:?}");
        }
    }

    #[test]
    fn a_descriptor_s_fdinfo_gives_the_mount_id_statx_reports() {
        let scratch = tempfile::tempdir().unwrap();
        std::fs::create_dir(scratch.path().join("d")).unwrap();
        std::fs::write(scratch.path().join("f"), b"f").unwrap();
        std::os::unix::fs::symlink("f", scratch.path().join("l")).unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        for (name, itself) in [(c"", true), (c"d", false), (c"f", false), (c"l", false)] {
            let from_statx = stat_at(&dir, name, itself).unwrap().mount;
            assert_eq!(fdinfo_mount_id(&dir, name, itself).unwrap(), from_statx, "{name:?}");
        }
        assert_eq!(mount_id_in("pos:\t0\nflags:\t012100000\nmnt_id:\t29\nino:\t5\n"), Some(29));
        assert_eq!(mount_id_in("pos:\t0\n"), None);
    }
}
