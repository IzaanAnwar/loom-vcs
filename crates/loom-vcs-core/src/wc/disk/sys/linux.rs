//! Linux: `renameat2` with `RENAME_EXCHANGE` and `RENAME_NOREPLACE`, `statx` birth times and `syncfs`.

use std::ffi::CStr;
use std::io;

use super::stat::kind_of;
use super::{Dir, Fence, Stat, Time, check};

/// This boot's id: the kernel's random id for the boot.
pub fn boot_id() -> io::Result<Vec<u8>> {
    Ok(std::fs::read("/proc/sys/kernel/random/boot_id")?.trim_ascii().to_vec())
}

/// `name` in `dir` without following a link, or `dir` itself when `itself`, with the mount id `statx` reports. A kernel
/// older than mount ids (5.8) gives the device in its place for every entry alike.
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
        mount: if stx.stx_mask & libc::STATX_MNT_ID != 0 { stx.stx_mnt_id } else { dev },
        mtime: time(stx.stx_mtime),
        ctime: time(stx.stx_ctime),
        blocks: stx.stx_blocks,
        nlink: u64::from(stx.stx_nlink),
    })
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
}
