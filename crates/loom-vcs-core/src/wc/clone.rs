//! Copy-on-write clones of directory trees: how a working copy is made from a seed in about a second without
//! duplicating data blocks.
//!
//! Each platform has a ladder of methods, tried in order:
//!
//! | Platform | Methods |
//! |---|---|
//! | macOS (APFS) | `copyfile(3)` with `COPYFILE_CLONE | COPYFILE_RECURSIVE`, in parallel per top-level entry; directory `clonefile(2)`; copy |
//! | Linux (btrfs) | subvolume snapshot; `FICLONE` per file in parallel; copy |
//! | Linux (XFS, bcachefs) | `FICLONE` per file in parallel; copy |
//! | Windows (ReFS, Dev Drive) | `FSCTL_DUPLICATE_EXTENTS_TO_FILE` per file in parallel; copy |
//!
//! A clone never hardlinks: a write through a hardlink would change the seed and every other working copy.
//!
//! One file at a time, named relative to open directories, the ladder is `file_ladder`: `clonefileat(2)` on macOS,
//! `FICLONE` on Linux, then a copy. Both the trees here and the builds of `wc::disk` go through it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// macOS: `copyfile(3)` with `COPYFILE_CLONE | COPYFILE_RECURSIVE`, one call per top-level entry, in parallel.
    CopyfileClone,
    /// macOS: one `clonefile(2)` call per top-level entry, in parallel (clonefile(2) discourages directories).
    DirClonefile,
    /// Linux btrfs: the seed is a subvolume; the clone is a writable snapshot of it.
    BtrfsSnapshot,
    /// Linux: `ioctl(FICLONE)` per file, in parallel.
    Ficlone,
    /// Windows ReFS and Dev Drive: `FSCTL_DUPLICATE_EXTENTS_TO_FILE` per file, in parallel.
    BlockClone,
    /// A plain copy of every byte; works everywhere, shares nothing.
    Copy,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Self::CopyfileClone => "copyfile_clone",
            Self::DirClonefile => "dir_clonefile",
            Self::BtrfsSnapshot => "btrfs_snapshot",
            Self::Ficlone => "ficlone",
            Self::BlockClone => "block_clone",
            Self::Copy => "copy",
        }
    }
}

/// This platform's ladder, best first.
pub fn ladder() -> Vec<Method> {
    if cfg!(target_os = "macos") {
        vec![Method::CopyfileClone, Method::DirClonefile, Method::Copy]
    } else if cfg!(target_os = "linux") {
        vec![Method::BtrfsSnapshot, Method::Ficlone, Method::Copy]
    } else if cfg!(windows) {
        vec![Method::BlockClone, Method::Copy]
    } else {
        vec![Method::Copy]
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub entries: u64,
    pub elapsed: Duration,
}

/// Clones `src` (a directory) to `dst` (which must not exist) with `method`, using up to `threads` threads.
pub fn clone_tree(src: &Path, dst: &Path, method: Method, threads: usize) -> Result<Stats> {
    if dst.symlink_metadata().is_ok() {
        return Err(Error::Refused(format!("{} already exists", dst.display())));
    }
    if !src.is_dir() {
        return Err(Error::NotFound(format!("{} is not a directory", src.display())));
    }
    let started = Instant::now();
    let entries = match method {
        Method::CopyfileClone | Method::DirClonefile => per_top_level_entry(src, dst, threads, method)?,
        Method::BtrfsSnapshot => platform::btrfs_snapshot(src, dst)?,
        Method::Ficlone | Method::BlockClone | Method::Copy => per_file(src, dst, threads, method)?,
    };
    Ok(Stats { entries, elapsed: started.elapsed() })
}

/// Clones one regular file with `method` (never through a hardlink).
pub fn clone_file(src: &Path, dst: &Path, method: Method) -> Result<()> {
    match method {
        Method::CopyfileClone => platform::copyfile_clone(src, dst),
        Method::DirClonefile => platform::clonefile(src, dst),
        Method::Ficlone => by_rung(Rung::Ficlone, src, dst),
        Method::BlockClone => platform::block_clone(src, dst),
        Method::Copy => by_rung(Rung::Copy, src, dst),
        Method::BtrfsSnapshot => Err(Error::Refused("a snapshot clones a subvolume, not a file".into())),
    }
}

/// One file by one rung of `file_ladder`, named by paths.
#[cfg(unix)]
fn by_rung(rung: Rung, src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    let c = |path: &Path| {
        std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| Error::Refused(format!("{} has a NUL byte", path.display())))
    };
    let mode = std::fs::symlink_metadata(src).map_err(Error::io(src.display()))?.permissions().mode();
    let (from, to) = (c(src)?, c(dst)?);
    clone_file_at(At::cwd(&from), At::cwd(&to), (mode & 0o7777) as libc::mode_t, &[rung])
        .map(drop)
        .map_err(Error::io(format!("{} {}", rung.name(), src.display())))
}

#[cfg(not(unix))]
fn by_rung(rung: Rung, src: &Path, dst: &Path) -> Result<()> {
    match rung {
        Rung::Copy => std::fs::copy(src, dst).map(drop).map_err(Error::io(src.display())),
        Rung::Clonefile | Rung::Ficlone => Err(Error::Refused(format!("{} is not on this platform", rung.name()))),
    }
}

/// Tries each method of the ladder in turn; returns the one that worked. A failed attempt leaves nothing behind
/// except a partial clone in `dst`, which is moved aside to `<dst>.failed-<method>` (never deleted).
pub fn clone_with_ladder(src: &Path, dst: &Path, threads: usize) -> Result<(Method, Stats)> {
    let mut last = None;
    for method in ladder() {
        match clone_tree(src, dst, method, threads) {
            Ok(stats) => return Ok((method, stats)),
            Err(e) => {
                if dst.symlink_metadata().is_ok() {
                    let aside = PathBuf::from(format!("{}.failed-{}", dst.display(), method.name()));
                    std::fs::rename(dst, &aside).map_err(Error::io(aside.display()))?;
                }
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| Error::Refused("no clone method on this platform".into())))
}

/// One way to make a regular file a copy of another, best first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rung {
    /// macOS `clonefileat(2)`: the new file shares every block with the old one.
    Clonefile,
    /// Linux `ioctl(FICLONE)` into a new file: it shares every extent with the old one.
    Ficlone,
    /// The data copied region by region, so a hole stays a hole.
    Copy,
}

impl Rung {
    pub fn name(self) -> &'static str {
        match self {
            Self::Clonefile => "clonefile",
            Self::Ficlone => "ficlone",
            Self::Copy => "copy",
        }
    }
}

/// This platform's ladder for one file, best first.
pub fn file_ladder() -> &'static [Rung] {
    if cfg!(target_os = "macos") {
        &[Rung::Clonefile, Rung::Copy]
    } else if cfg!(target_os = "linux") {
        &[Rung::Ficlone, Rung::Copy]
    } else {
        &[Rung::Copy]
    }
}

/// A name inside an open directory, or inside the current one.
#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
pub struct At<'a> {
    pub dir: std::os::fd::RawFd,
    pub name: &'a std::ffi::CStr,
}

#[cfg(unix)]
impl<'a> At<'a> {
    /// `name` inside `dir`, which must stay open while this is used.
    pub fn new(dir: &'a impl std::os::fd::AsRawFd, name: &'a std::ffi::CStr) -> Self {
        Self { dir: dir.as_raw_fd(), name }
    }

    /// `name` as a path from the current directory.
    pub fn cwd(name: &'a std::ffi::CStr) -> Self {
        Self { dir: libc::AT_FDCWD, name }
    }
}

/// Makes `to` a copy of the regular file `from`, by the first rung of `ladder` the volume takes, and says which. Every
/// rung keeps the bytes, holes included, and the permission bits: a clone keeps the source's and a copy is given
/// `mode`, so callers pass the source's. A clone also keeps extended attributes, ACLs and flags, which a copy does
/// not, so nothing may rely on them. A link is never followed and nothing at `to` is ever replaced. A rung the volume
/// refuses, or any failure, leaves nothing this call made at `to`.
#[cfg(unix)]
pub fn clone_file_at(from: At, to: At, mode: libc::mode_t, ladder: &[Rung]) -> std::io::Result<Rung> {
    let source = unix::open_regular(from)?;
    let mut refused = None;
    for &rung in ladder {
        match unix::attempt(rung, &source, to, mode) {
            Ok(()) => return Ok(rung),
            Err(e) if unix::is_refusal(&e) => refused = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(refused.unwrap_or_else(|| std::io::Error::from_raw_os_error(libc::ENOTSUP)))
}

/// Runs `f` on a volume that refuses each rung in `rungs` on this thread, as one that cannot clone would. A refused
/// rung other than `Clonefile` refuses after making its file, so the failed file is discarded.
#[cfg(all(unix, feature = "test-fault"))]
pub fn refusing<T>(rungs: &[Rung], f: impl FnOnce() -> T) -> T {
    unix::REFUSED.with(|r| *r.borrow_mut() = rungs.to_vec());
    let out = f();
    unix::REFUSED.with(|r| r.borrow_mut().clear());
    out
}

/// Runs `meanwhile` on this thread when a failed rung next discards its file, before it looks at the name: another
/// process acting in that gap.
#[cfg(all(unix, feature = "test-fault"))]
pub fn before_discard(meanwhile: impl FnOnce() + 'static) {
    unix::MEANWHILE.with(|m| *m.borrow_mut() = Some(Box::new(meanwhile)));
}

#[cfg(unix)]
mod unix {
    use std::io;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    use super::{At, Rung};

    #[cfg(feature = "test-fault")]
    thread_local! {
        pub(super) static REFUSED: std::cell::RefCell<Vec<Rung>> = const { std::cell::RefCell::new(Vec::new()) };
        pub(super) static MEANWHILE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    }

    #[cfg(feature = "test-fault")]
    fn refused(rung: Rung) -> io::Result<()> {
        if REFUSED.with(|r| r.borrow().contains(&rung)) {
            return Err(io::Error::from_raw_os_error(libc::ENOTSUP));
        }
        Ok(())
    }

    /// The errors of a volume or kernel that cannot take a rung, as opposed to a file that cannot be copied.
    pub(super) fn is_refusal(e: &io::Error) -> bool {
        e.raw_os_error().is_some_and(|n| {
            [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EXDEV, libc::EINVAL, libc::ENOSYS, libc::ENOTTY].contains(&n)
        })
    }

    /// Opens the source once, never through a link, and only if it is a regular file: every rung then copies what that
    /// descriptor names, whatever is put at the name meanwhile.
    pub(super) fn open_regular(from: At) -> io::Result<std::fs::File> {
        let file = open(from, libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY, 0)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
        }
        Ok(file)
    }

    pub(super) fn attempt(rung: Rung, source: &std::fs::File, to: At, mode: libc::mode_t) -> io::Result<()> {
        if rung == Rung::Clonefile {
            #[cfg(feature = "test-fault")]
            refused(rung)?;
            return clonefile(source, to);
        }
        let target = open(to, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW, mode)?;
        let filled = fill(rung, source, &target, mode);
        if filled.is_err() {
            discard(to, &target);
        }
        filled
    }

    fn fill(rung: Rung, source: &std::fs::File, target: &std::fs::File, mode: libc::mode_t) -> io::Result<()> {
        #[cfg(feature = "test-fault")]
        refused(rung)?;
        if rung == Rung::Ficlone {
            ficlone(source, target)?;
        } else {
            copy_data(source, target)?;
        }
        // The creation mode passed through the umask.
        check(unsafe { libc::fchmod(target.as_raw_fd(), mode) })
    }

    /// Unlinks the file a failed attempt made, but only while `to` still names it: the destination may be anywhere,
    /// and another process may have put its own file at that name since.
    fn discard(to: At, target: &std::fs::File) {
        use std::os::unix::fs::MetadataExt as _;
        #[cfg(feature = "test-fault")]
        if let Some(meanwhile) = MEANWHILE.with(|m| m.borrow_mut().take()) {
            meanwhile();
        }
        let Ok(made) = target.metadata() else { return };
        let mut there = unsafe { std::mem::zeroed::<libc::stat>() };
        let flags = libc::AT_SYMLINK_NOFOLLOW;
        if unsafe { libc::fstatat(to.dir, to.name.as_ptr(), &raw mut there, flags) } == 0
            && (there.st_dev as u64, there.st_ino as u64) == (made.dev(), made.ino())
        {
            unsafe { libc::unlinkat(to.dir, to.name.as_ptr(), 0) };
        }
    }

    /// Copies the data of `source` region by region at the same offsets, then sets the length, so a hole in the
    /// source stays a hole in the copy. Where the volume cannot tell data from holes, the whole file is one region.
    fn copy_data(source: &std::fs::File, target: &std::fs::File) -> io::Result<()> {
        let len = source.metadata()?.len();
        let mut at = 0;
        while at < len {
            let Some(data) = seek(source, at, libc::SEEK_DATA, at)? else { break };
            let end = seek(source, data, libc::SEEK_HOLE, len)?.unwrap_or(len).min(len);
            if end <= data {
                break;
            }
            copy_range(source, target, data, end - data)?;
            at = end;
        }
        target.set_len(len)
    }

    /// `lseek` to the next data or hole at or after `at`; `None` past the last data, and `otherwise` where the volume
    /// cannot seek that way.
    fn seek(file: &std::fs::File, at: u64, whence: libc::c_int, otherwise: u64) -> io::Result<Option<u64>> {
        let offset = libc::off_t::try_from(at).map_err(io::Error::other)?;
        let found = unsafe { libc::lseek(file.as_raw_fd(), offset, whence) };
        if found >= 0 {
            return Ok(Some(found as u64));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ENXIO) => Ok(None),
            Some(libc::EINVAL) => Ok(Some(otherwise)),
            _ => Err(e),
        }
    }

    fn copy_range(source: &std::fs::File, target: &std::fs::File, mut at: u64, mut left: u64) -> io::Result<()> {
        use std::os::unix::fs::FileExt as _;
        let mut buffer = vec![0u8; left.min(1 << 20) as usize];
        while left > 0 {
            let want = left.min(buffer.len() as u64) as usize;
            let read = source.read_at(&mut buffer[..want], at)?;
            if read == 0 {
                break;
            }
            target.write_all_at(&buffer[..read], at)?;
            at += read as u64;
            left -= read as u64;
        }
        Ok(())
    }

    fn open(at: At, flags: libc::c_int, mode: libc::mode_t) -> io::Result<std::fs::File> {
        let fd = unsafe { libc::openat(at.dir, at.name.as_ptr(), flags | libc::O_CLOEXEC, libc::c_uint::from(mode)) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn check(rc: libc::c_int) -> io::Result<()> {
        if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// `fclonefileat`: the file the descriptor names, cloned to a new name that must be free.
    #[cfg(target_os = "macos")]
    fn clonefile(source: &std::fs::File, to: At) -> io::Result<()> {
        check(unsafe { libc::fclonefileat(source.as_raw_fd(), to.dir, to.name.as_ptr(), 0) })
    }

    #[cfg(not(target_os = "macos"))]
    fn clonefile(_: &std::fs::File, _: At) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    }

    #[cfg(target_os = "linux")]
    fn ficlone(source: &std::fs::File, target: &std::fs::File) -> io::Result<()> {
        check(unsafe { libc::ioctl(target.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) })
    }

    #[cfg(not(target_os = "linux"))]
    fn ficlone(_: &std::fs::File, _: &std::fs::File) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENOTSUP))
    }
}

fn run_parallel<T: Send>(items: Vec<T>, threads: usize, f: impl Fn(T) -> Result<u64> + Sync) -> Result<u64> {
    let queue = Mutex::new(items);
    let total = Mutex::new(Ok(0u64));
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| {
                loop {
                    let Some(item) = queue.lock().expect("queue").pop() else { break };
                    let r = f(item);
                    let mut t = total.lock().expect("total");
                    match (&mut *t, r) {
                        (Ok(sum), Ok(n)) => *sum += n,
                        (Ok(_), Err(e)) => *t = Err(e),
                        (Err(_), _) => {}
                    }
                }
            });
        }
    });
    total.into_inner().expect("total")
}

fn per_top_level_entry(src: &Path, dst: &Path, threads: usize, method: Method) -> Result<u64> {
    std::fs::create_dir(dst).map_err(Error::io(dst.display()))?;
    copy_dir_permissions(src, dst)?;
    let entries: Vec<PathBuf> = std::fs::read_dir(src)
        .map_err(Error::io(src.display()))?
        .map(|e| e.map(|e| e.path()).map_err(Error::io(src.display())))
        .collect::<Result<_>>()?;
    run_parallel(entries, threads, |entry| {
        let target = dst.join(entry.file_name().expect("entry name"));
        match method {
            Method::CopyfileClone => platform::copyfile_clone(&entry, &target)?,
            Method::DirClonefile => platform::clonefile(&entry, &target)?,
            _ => unreachable!("only directory-capable methods come here"),
        }
        Ok(1)
    })
}

fn copy_dir_permissions(src: &Path, dst: &Path) -> Result<()> {
    let perms = std::fs::metadata(src).map_err(Error::io(src.display()))?.permissions();
    std::fs::set_permissions(dst, perms).map_err(Error::io(dst.display()))
}

/// Recreates the directory tree, then clones (or copies) every file in parallel. Symlinks are recreated as links.
fn per_file(src: &Path, dst: &Path, threads: usize, method: Method) -> Result<u64> {
    let mut files = vec![];
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from, to)) = stack.pop() {
        std::fs::create_dir(&to).map_err(Error::io(to.display()))?;
        copy_dir_permissions(&from, &to)?;
        for entry in std::fs::read_dir(&from).map_err(Error::io(from.display()))? {
            let entry = entry.map_err(Error::io(from.display()))?;
            let kind = entry.file_type().map_err(Error::io(entry.path().display()))?;
            let target = to.join(entry.file_name());
            if kind.is_dir() {
                stack.push((entry.path(), target));
            } else if kind.is_symlink() {
                let link = std::fs::read_link(entry.path()).map_err(Error::io(entry.path().display()))?;
                platform::symlink(&link, &target)?;
            } else {
                files.push((entry.path(), target));
            }
        }
    }
    let count = files.len() as u64;
    run_parallel(files, threads, |(from, to)| {
        clone_file(&from, &to, method)?;
        Ok(1)
    })?;
    Ok(count)
}

/// Bytes of `path` (a file or tree) not shared with any other file through clones, on file systems that report it.
/// `du` counts shared blocks once per clone, so disk guards must use this instead.
pub fn private_bytes(path: &Path) -> Result<Option<u64>> {
    platform::private_bytes(path)
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    use crate::error::{Error, Result};

    fn c(path: &Path) -> Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| Error::Refused(format!("{} has a NUL byte", path.display())))
    }

    pub(super) fn copyfile_clone(src: &Path, dst: &Path) -> Result<()> {
        let (s, d) = (c(src)?, c(dst)?);
        let flags = libc::COPYFILE_CLONE | libc::COPYFILE_RECURSIVE | libc::COPYFILE_NOFOLLOW;
        // SAFETY: both paths are valid NUL-terminated strings; a null state is allowed.
        let rc = unsafe { libc::copyfile(s.as_ptr(), d.as_ptr(), std::ptr::null_mut(), flags) };
        if rc != 0 {
            return Err(Error::io(format!("copyfile {}", src.display()))(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    /// From `<sys/clonefile.h>`: do not follow a symlink at the source.
    const CLONE_NOFOLLOW: u32 = 0x0001;

    pub(super) fn clonefile(src: &Path, dst: &Path) -> Result<()> {
        let (s, d) = (c(src)?, c(dst)?);
        // SAFETY: both paths are valid NUL-terminated strings.
        let rc = unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) };
        if rc != 0 {
            return Err(Error::io(format!("clonefile {}", src.display()))(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    pub(super) fn symlink(target: &Path, link: &Path) -> Result<()> {
        std::os::unix::fs::symlink(target, link).map_err(Error::io(link.display()))
    }

    pub(super) fn block_clone(_: &Path, _: &Path) -> Result<()> {
        Err(Error::Refused("block cloning is Windows-only".into()))
    }

    pub(super) fn btrfs_snapshot(_: &Path, _: &Path) -> Result<u64> {
        Err(Error::Refused("btrfs snapshots are Linux-only".into()))
    }

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
    const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x0000_0020;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C, packed(4))]
    struct PrivateSizeBuf {
        length: u32,
        returned: [u32; 5],
        private_size: i64,
    }

    fn file_private_size(path: &Path) -> Result<Option<u64>> {
        let p = c(path)?;
        let mut list = AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: ATTR_CMN_RETURNED_ATTRS,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: ATTR_CMNEXT_PRIVATESIZE,
        };
        let mut buf = PrivateSizeBuf { length: 0, returned: [0; 5], private_size: 0 };
        // SAFETY: `list` and `buf` are valid for the sizes passed; the kernel writes at most `size_of(buf)` bytes.
        let rc = unsafe {
            libc::getattrlist(
                p.as_ptr(),
                (&raw mut list).cast(),
                (&raw mut buf).cast(),
                std::mem::size_of::<PrivateSizeBuf>(),
                libc::FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        if rc != 0 {
            return Err(Error::io(format!("getattrlist {}", path.display()))(std::io::Error::last_os_error()));
        }
        let returned = buf.returned;
        if returned[4] & ATTR_CMNEXT_PRIVATESIZE == 0 {
            return Ok(None);
        }
        let size = buf.private_size;
        Ok(Some(u64::try_from(size).unwrap_or(0)))
    }

    pub(super) fn private_bytes(path: &Path) -> Result<Option<u64>> {
        let meta = std::fs::symlink_metadata(path).map_err(Error::io(path.display()))?;
        if !meta.is_dir() {
            return if meta.is_file() { file_private_size(path) } else { Ok(Some(0)) };
        }
        let mut total = 0u64;
        let mut stack = vec![path.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).map_err(Error::io(dir.display()))? {
                let entry = entry.map_err(Error::io(dir.display()))?;
                let kind = entry.file_type().map_err(Error::io(entry.path().display()))?;
                if kind.is_dir() {
                    stack.push(entry.path());
                } else if kind.is_file() {
                    match file_private_size(&entry.path())? {
                        Some(n) => total += n,
                        None => return Ok(None),
                    }
                }
            }
        }
        Ok(Some(total))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::os::fd::AsRawFd as _;
    use std::path::Path;

    use crate::error::{Error, Result};

    pub(super) fn copyfile_clone(_: &Path, _: &Path) -> Result<()> {
        Err(Error::Refused("copyfile(3) is macOS-only".into()))
    }

    pub(super) fn clonefile(_: &Path, _: &Path) -> Result<()> {
        Err(Error::Refused("clonefile(2) is macOS-only".into()))
    }

    pub(super) fn symlink(target: &Path, link: &Path) -> Result<()> {
        std::os::unix::fs::symlink(target, link).map_err(Error::io(link.display()))
    }

    pub(super) fn block_clone(_: &Path, _: &Path) -> Result<()> {
        Err(Error::Refused("block cloning is Windows-only".into()))
    }

    /// `BTRFS_IOC_SNAP_CREATE_V2`: a writable snapshot of the subvolume `src`, named `dst`, in constant time.
    pub(super) fn btrfs_snapshot(src: &Path, dst: &Path) -> Result<u64> {
        #[repr(C)]
        struct VolArgsV2 {
            fd: i64,
            transid: u64,
            flags: u64,
            unused: [u64; 4],
            name: [u8; 4040],
        }
        const BTRFS_IOCTL_MAGIC: u64 = 0x94;
        // _IOW(BTRFS_IOCTL_MAGIC, 23, struct btrfs_ioctl_vol_args_v2)
        const BTRFS_IOC_SNAP_CREATE_V2: u64 =
            (1 << 30) | ((std::mem::size_of::<VolArgsV2>() as u64) << 16) | (BTRFS_IOCTL_MAGIC << 8) | 23;
        let parent = dst.parent().ok_or_else(|| Error::Refused("a snapshot needs a parent directory".into()))?;
        let name = dst.file_name().ok_or_else(|| Error::Refused("a snapshot needs a name".into()))?;
        let name = std::os::unix::ffi::OsStrExt::as_bytes(name);
        if name.len() >= 4040 {
            return Err(Error::Refused("snapshot name too long".into()));
        }
        let source = std::fs::File::open(src).map_err(Error::io(src.display()))?;
        let parent_dir = std::fs::File::open(parent).map_err(Error::io(parent.display()))?;
        let mut args =
            VolArgsV2 { fd: i64::from(source.as_raw_fd()), transid: 0, flags: 0, unused: [0; 4], name: [0; 4040] };
        args.name[..name.len()].copy_from_slice(name);
        // SAFETY: `args` is a valid, initialised btrfs_ioctl_vol_args_v2 and both descriptors are open.
        let rc = unsafe { libc::ioctl(parent_dir.as_raw_fd(), BTRFS_IOC_SNAP_CREATE_V2 as _, &raw mut args) };
        if rc != 0 {
            return Err(Error::io(format!("btrfs snapshot of {}", src.display()))(std::io::Error::last_os_error()));
        }
        Ok(1)
    }

    pub(super) fn private_bytes(_: &Path) -> Result<Option<u64>> {
        // btrfs reports exclusive bytes per subvolume through quota groups and XFS through FIEMAP's shared flag;
        // both need a real Linux machine to build against and are measured in the Linux spike.
        Ok(None)
    }
}

#[cfg(windows)]
mod platform {
    use std::path::Path;

    use crate::error::{Error, Result};

    pub(super) fn copyfile_clone(_: &Path, _: &Path) -> Result<()> {
        Err(Error::Refused("copyfile(3) is macOS-only".into()))
    }

    pub(super) fn clonefile(_: &Path, _: &Path) -> Result<()> {
        Err(Error::Refused("clonefile(2) is macOS-only".into()))
    }

    pub(super) fn symlink(target: &Path, link: &Path) -> Result<()> {
        std::os::windows::fs::symlink_file(target, link).map_err(Error::io(link.display()))
    }

    pub(super) fn btrfs_snapshot(_: &Path, _: &Path) -> Result<u64> {
        Err(Error::Refused("btrfs snapshots are Linux-only".into()))
    }

    /// Clones one file with `FSCTL_DUPLICATE_EXTENTS_TO_FILE`: the destination is pre-sized, given the source's
    /// sparse flag, and filled in cluster-aligned ranges under 4 GiB each. Source and destination must be on the same
    /// ReFS or Dev Drive volume.
    pub(super) fn block_clone(src: &Path, dst: &Path) -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_SPARSE_FILE, GetDiskFreeSpaceW};
        use windows_sys::Win32::System::IO::DeviceIoControl;
        use windows_sys::Win32::System::Ioctl::{
            DUPLICATE_EXTENTS_DATA, FSCTL_DUPLICATE_EXTENTS_TO_FILE, FSCTL_SET_SPARSE,
        };

        let from = std::fs::File::open(src).map_err(Error::io(src.display()))?;
        let meta = from.metadata().map_err(Error::io(src.display()))?;
        let len = meta.len();
        let to = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .attributes(0)
            .open(dst)
            .map_err(Error::io(dst.display()))?;
        let io_err = |what: &str| Error::io(format!("{what} {}", src.display()))(std::io::Error::last_os_error());
        let mut returned = 0u32;
        if std::os::windows::fs::MetadataExt::file_attributes(&meta) & FILE_ATTRIBUTE_SPARSE_FILE != 0 {
            // SAFETY: valid handle; FSCTL_SET_SPARSE takes no input buffer here.
            let ok = unsafe {
                DeviceIoControl(
                    to.as_raw_handle() as HANDLE,
                    FSCTL_SET_SPARSE,
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io_err("marking sparse"));
            }
        }
        to.set_len(len).map_err(Error::io(dst.display()))?;
        if len == 0 {
            return Ok(());
        }
        let root: Vec<u16> = {
            let mut comps = dst.components();
            let prefix = comps.next().map(|c| c.as_os_str().to_os_string()).unwrap_or_default();
            let mut s: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(prefix.as_os_str()).collect();
            s.extend("\\\0".encode_utf16());
            s
        };
        let (mut spc, mut bps, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
        // SAFETY: `root` is a NUL-terminated wide string; the out pointers are valid.
        if unsafe { GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut free, &mut total) } == 0 {
            return Err(io_err("reading the cluster size"));
        }
        let cluster = u64::from(spc) * u64::from(bps);
        let aligned_len = len.div_ceil(cluster) * cluster;
        let max_chunk = ((1u64 << 32) - cluster) / cluster * cluster;
        let mut offset = 0u64;
        while offset < aligned_len {
            let chunk = (aligned_len - offset).min(max_chunk);
            let data = DUPLICATE_EXTENTS_DATA {
                FileHandle: from.as_raw_handle() as HANDLE,
                SourceFileOffset: offset as i64,
                TargetFileOffset: offset as i64,
                ByteCount: chunk as i64,
            };
            // SAFETY: `data` is a valid DUPLICATE_EXTENTS_DATA; both handles are open on the same volume.
            let ok = unsafe {
                DeviceIoControl(
                    to.as_raw_handle() as HANDLE,
                    FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                    (&raw const data).cast(),
                    std::mem::size_of::<DUPLICATE_EXTENTS_DATA>() as u32,
                    std::ptr::null_mut(),
                    0,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io_err("FSCTL_DUPLICATE_EXTENTS_TO_FILE"));
            }
            offset += chunk;
        }
        Ok(())
    }

    pub(super) fn private_bytes(_: &Path) -> Result<Option<u64>> {
        // Windows does not report unshared bytes per file; the Windows spike measures sampling on a real machine.
        Ok(None)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod platform {
    use std::path::Path;

    use crate::error::{Error, Result};

    fn unsupported<T>() -> Result<T> {
        Err(Error::Refused("no copy-on-write clone on this platform".into()))
    }
    pub(super) fn copyfile_clone(_: &Path, _: &Path) -> Result<()> {
        unsupported()
    }
    pub(super) fn clonefile(_: &Path, _: &Path) -> Result<()> {
        unsupported()
    }
    pub(super) fn symlink(_: &Path, _: &Path) -> Result<()> {
        unsupported()
    }
    pub(super) fn block_clone(_: &Path, _: &Path) -> Result<()> {
        unsupported()
    }
    pub(super) fn btrfs_snapshot(_: &Path, _: &Path) -> Result<u64> {
        unsupported()
    }
    pub(super) fn private_bytes(_: &Path) -> Result<Option<u64>> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("top.txt"), "top\n").unwrap();
        std::fs::write(root.join("a/b/deep.bin"), vec![7u8; 300_000]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(root.join("a/run.sh"), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(root.join("a/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("top.txt", root.join("link")).unwrap();
        }
    }

    fn same_tree(a: &Path, b: &Path) {
        let mut stack = vec![(a.to_path_buf(), b.to_path_buf())];
        while let Some((x, y)) = stack.pop() {
            let mut xs: Vec<_> = std::fs::read_dir(&x).unwrap().map(|e| e.unwrap().file_name()).collect();
            let mut ys: Vec<_> = std::fs::read_dir(&y).unwrap().map(|e| e.unwrap().file_name()).collect();
            xs.sort();
            ys.sort();
            assert_eq!(xs, ys, "{}", x.display());
            for name in xs {
                let (px, py) = (x.join(&name), y.join(&name));
                let (mx, my) = (std::fs::symlink_metadata(&px).unwrap(), std::fs::symlink_metadata(&py).unwrap());
                assert_eq!(mx.file_type(), my.file_type(), "{}", px.display());
                if mx.is_dir() {
                    stack.push((px, py));
                } else if mx.file_type().is_symlink() {
                    assert_eq!(std::fs::read_link(&px).unwrap(), std::fs::read_link(&py).unwrap());
                } else {
                    assert_eq!(std::fs::read(&px).unwrap(), std::fs::read(&py).unwrap());
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        assert_eq!(mx.permissions().mode(), my.permissions().mode(), "{}", px.display());
                    }
                }
            }
        }
    }

    #[test]
    fn every_method_on_the_ladder_makes_an_identical_tree_that_writes_never_reach_the_seed() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        for method in ladder().into_iter().filter(|m| *m != Method::BtrfsSnapshot) {
            let dst = dir.path().join(method.name());
            // APFS clones everywhere on macOS; on Linux and Windows CI the disk may be ext4 or NTFS, where only a
            // copy works, and the ladder moves on.
            let must_work = cfg!(target_os = "macos") || method == Method::Copy;
            match clone_tree(&seed, &dst, method, 4) {
                Ok(_) => {}
                Err(e) if !must_work => {
                    eprintln!("{} unavailable on this disk: {e}", method.name());
                    continue;
                }
                Err(e) => panic!("{} failed: {e}", method.name()),
            }
            same_tree(&seed, &dst);
            std::fs::write(dst.join("a/b/deep.bin"), b"changed").unwrap();
            assert_eq!(
                std::fs::read(seed.join("a/b/deep.bin")).unwrap(),
                vec![7u8; 300_000],
                "{} wrote through",
                method.name()
            );
        }
    }

    #[test]
    fn a_clone_never_overwrites_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        let dst = dir.path().join("taken");
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(dst.join("keep.txt"), "mine").unwrap();
        for method in ladder() {
            assert!(clone_tree(&seed, &dst, method, 2).is_err());
        }
        assert_eq!(std::fs::read_to_string(dst.join("keep.txt")).unwrap(), "mine");
    }

    /// A file made through each later rung of the ladder, with the rungs before it refused as a volume that cannot clone
    /// refuses them: the copy is whole, with the mode it had. The test's own volume may refuse a rung too (ext4 has no
    /// FICLONE), so a rung is only known to be used when every rung before it is refused.
    #[cfg(all(unix, feature = "test-fault"))]
    #[test]
    fn a_refused_rung_moves_the_file_down_the_ladder_and_the_copy_is_whole() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::File::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("a"), vec![5u8; 300_000]).unwrap();
        std::fs::set_permissions(dir.path().join("a"), std::fs::Permissions::from_mode(0o751)).unwrap();
        let ladder = file_ladder();
        for n in 0..ladder.len() {
            let to = std::ffi::CString::new(format!("copy-{n}")).unwrap();
            let used =
                refusing(&ladder[..n], || clone_file_at(At::new(&root, c"a"), At::new(&root, &to), 0o751, ladder))
                    .unwrap();
            assert!(ladder[n..].contains(&used), "with {:?} refused, {} was used", &ladder[..n], used.name());
            let made = dir.path().join(to.to_str().unwrap());
            assert_eq!(std::fs::read(&made).unwrap(), vec![5u8; 300_000], "{} copied it whole", used.name());
            assert_eq!(std::fs::metadata(&made).unwrap().permissions().mode() & 0o7777, 0o751);
        }
        let refused = refusing(ladder, || clone_file_at(At::new(&root, c"a"), At::new(&root, c"none"), 0o644, ladder));
        assert!(refused.is_err_and(|e| e.raw_os_error() == Some(libc::ENOTSUP)));
        assert!(!dir.path().join("none").exists(), "a refused rung leaves nothing behind");
    }

    /// A failed rung discards only the file it made: when another process has put its own file at that name since,
    /// that file stays.
    #[cfg(all(unix, feature = "test-fault"))]
    #[test]
    fn a_failed_copy_never_removes_a_file_another_process_put_at_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::File::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("a"), "a").unwrap();
        let (to, aside) = (dir.path().join("to"), dir.path().join("aside"));
        before_discard(move || {
            std::fs::rename(&to, &aside).unwrap();
            std::fs::write(&to, "theirs").unwrap();
        });
        let failed = refusing(&[Rung::Copy], || {
            clone_file_at(At::new(&root, c"a"), At::new(&root, c"to"), 0o644, &[Rung::Copy])
        });
        assert!(failed.is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join("to")).unwrap(), "theirs");

        let failed = refusing(&[Rung::Copy], || {
            clone_file_at(At::new(&root, c"a"), At::new(&root, c"own"), 0o644, &[Rung::Copy])
        });
        assert!(failed.is_err());
        assert!(!dir.path().join("own").exists(), "with nothing put there, the failed file is gone");
    }

    /// The copy rung copies data, not holes: a sparse file stays sparse, and reads back the same.
    #[cfg(unix)]
    #[test]
    fn a_copy_keeps_a_sparse_file_sparse() {
        use std::os::unix::fs::{FileExt as _, MetadataExt as _};
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::File::open(dir.path()).unwrap();
        let sparse = std::fs::File::create(dir.path().join("sparse")).unwrap();
        sparse.set_len(64 << 20).unwrap();
        sparse.write_all_at(b"head", 0).unwrap();
        sparse.write_all_at(b"tail", (64 << 20) - 4).unwrap();
        drop(sparse);
        clone_file_at(At::new(&root, c"sparse"), At::new(&root, c"copy"), 0o644, &[Rung::Copy]).unwrap();
        let (from, to) = (dir.path().join("sparse"), dir.path().join("copy"));
        assert_eq!(std::fs::read(&from).unwrap(), std::fs::read(&to).unwrap());
        let allocated = std::fs::metadata(&to).unwrap().blocks() * 512;
        assert!(allocated < 8 << 20, "{allocated} bytes allocated for 8 bytes of data");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_clone_never_follows_a_link_or_replaces_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::File::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("a"), "a").unwrap();
        std::fs::write(dir.path().join("taken"), "mine").unwrap();
        std::os::unix::fs::symlink("a", dir.path().join("link")).unwrap();
        for rung in file_ladder() {
            assert!(clone_file_at(At::new(&root, c"a"), At::new(&root, c"taken"), 0o644, &[*rung]).is_err());
            assert!(clone_file_at(At::new(&root, c"link"), At::new(&root, c"out"), 0o644, &[*rung]).is_err());
        }
        assert_eq!(std::fs::read_to_string(dir.path().join("taken")).unwrap(), "mine");
        assert!(!dir.path().join("out").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_fresh_clone_has_almost_no_private_bytes_and_a_rewritten_file_does() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        let dst = dir.path().join("clone");
        clone_tree(&seed, &dst, Method::CopyfileClone, 2).unwrap();
        let fresh = private_bytes(&dst).unwrap().expect("APFS reports private size");
        assert!(fresh < 300_000, "a fresh clone shares the 300 KB file: {fresh}");
        std::fs::write(dst.join("a/b/deep.bin"), vec![9u8; 300_000]).unwrap();
        let after = private_bytes(&dst).unwrap().unwrap();
        assert!(after >= 300_000, "the rewritten file is private: {after}");
    }
}
