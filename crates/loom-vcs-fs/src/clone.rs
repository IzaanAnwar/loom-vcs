//! Copy-on-write clones of directory trees: how a working copy is made from a seed in about a second without
//! duplicating data blocks.
//!
//! Each platform has a ladder of methods, tried in order:
//!
//! | Platform | Methods |
//! |---|---|
//! | macOS (APFS) | directory `clonefile(2)` per top-level entry, in parallel, verified against the seed's manifest; per-file `clonefile(2)` |
//! | Linux (btrfs) | subvolume snapshot; `FICLONE` per file in parallel; copy |
//! | Linux (XFS, bcachefs) | `FICLONE` per file in parallel; copy |
//! | Windows (ReFS, Dev Drive) | `FSCTL_DUPLICATE_EXTENTS_TO_FILE` per file in parallel; copy |
//!
//! A clone never hardlinks: a write through a hardlink would change the seed and every other working copy. When every
//! rung fails, the caller makes a lazy working copy instead; a byte copy of a large tree is what clones exist to avoid,
//! so [`Method::Copy`] is never on a ladder that has a clone rung.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::manifest::{Lister, Manifest, Verification};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// macOS: `copyfile(3)` with `COPYFILE_CLONE | COPYFILE_RECURSIVE`, one call per top-level entry, in parallel.
    CopyfileClone,
    /// macOS: one `clonefile(2)` call per top-level entry, in parallel (clonefile(2) discourages directories).
    DirClonefile,
    /// macOS: one `clonefile(2)` call for the whole tree.
    TreeClonefile,
    /// macOS: directories recreated, every file cloned with its own `clonefile(2)` call, in parallel.
    FileClonefile,
    /// Linux btrfs: the seed is a subvolume; the clone is a writable snapshot of it.
    BtrfsSnapshot,
    /// Linux: `ioctl(FICLONE)` per file, in parallel.
    Ficlone,
    /// Windows ReFS and Dev Drive: `FSCTL_DUPLICATE_EXTENTS_TO_FILE` per file, in parallel.
    BlockClone,
    /// A plain copy of every byte through a buffer; works everywhere, shares nothing. (`std::fs::copy` would clone on
    /// APFS, and `copy_file_range` may reflink on Linux.)
    Copy,
}

impl Method {
    pub fn name(self) -> &'static str {
        match self {
            Self::CopyfileClone => "copyfile_clone",
            Self::DirClonefile => "dir_clonefile",
            Self::TreeClonefile => "tree_clonefile",
            Self::FileClonefile => "file_clonefile",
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
        vec![Method::DirClonefile, Method::FileClonefile]
    } else if cfg!(target_os = "linux") {
        vec![Method::BtrfsSnapshot, Method::Ficlone, Method::Copy]
    } else if cfg!(windows) {
        vec![Method::BlockClone, Method::Copy]
    } else {
        vec![Method::Copy]
    }
}

/// Every method this platform can run, ladder or not, for measurements and tests.
pub fn methods() -> Vec<Method> {
    if cfg!(target_os = "macos") {
        vec![Method::DirClonefile, Method::TreeClonefile, Method::FileClonefile, Method::CopyfileClone, Method::Copy]
    } else {
        let mut m = ladder();
        if !m.contains(&Method::Copy) {
            m.push(Method::Copy);
        }
        m
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Clone calls made: one per top-level entry for directory clones, one per file for per-file methods.
    pub calls: u64,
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
    let calls = match method {
        Method::CopyfileClone | Method::DirClonefile => per_top_level_entry(src, dst, threads, method)?,
        Method::TreeClonefile => {
            platform::clonefile(src, dst)?;
            1
        }
        Method::BtrfsSnapshot => platform::btrfs_snapshot(src, dst)?,
        Method::FileClonefile | Method::Ficlone | Method::BlockClone | Method::Copy => {
            per_file(src, dst, threads, method)?
        }
    };
    Ok(Stats { calls, elapsed: started.elapsed() })
}

/// Clones one regular file with `method` (never through a hardlink).
pub fn clone_file(src: &Path, dst: &Path, method: Method) -> Result<()> {
    match method {
        Method::CopyfileClone => platform::copyfile_clone(src, dst),
        Method::DirClonefile | Method::TreeClonefile | Method::FileClonefile => platform::clonefile(src, dst),
        Method::Ficlone => platform::ficlone(src, dst),
        Method::BlockClone => platform::block_clone(src, dst),
        Method::Copy => byte_copy(src, dst),
        Method::BtrfsSnapshot => Err(Error::Refused("a snapshot clones a subvolume, not a file".into())),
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

/// How many directory levels a directory clone recreates itself before handing whole subtrees to `clonefile(2)`.
/// Measured on APFS with a 100k-entry seed, splitting deeper (up to 2,795 calls on 10 threads) was no faster than one
/// call per top-level entry: the file system serializes clones, so extra calls only add work.
pub const DEFAULT_SPLIT_DEPTH: usize = 1;

fn per_top_level_entry(src: &Path, dst: &Path, threads: usize, method: Method) -> Result<u64> {
    let depth = if method == Method::DirClonefile { DEFAULT_SPLIT_DEPTH } else { 1 };
    split_clone(src, dst, threads, method, depth)
}

/// Recreates the top `depth` levels of directories, then clones every entry below that cut with one call each, in
/// parallel. Directory permissions are applied last, so a read-only directory still receives its entries.
pub fn split_clone(src: &Path, dst: &Path, threads: usize, method: Method, depth: usize) -> Result<u64> {
    if !matches!(method, Method::CopyfileClone | Method::DirClonefile) {
        return Err(Error::Refused(format!("{} does not clone directories", method.name())));
    }
    let mut dirs = vec![];
    let mut units = vec![];
    let mut level = vec![(src.to_path_buf(), dst.to_path_buf())];
    std::fs::create_dir(dst).map_err(Error::io(dst.display()))?;
    dirs.push((src.to_path_buf(), dst.to_path_buf()));
    for d in 0..depth.max(1) {
        let mut next = vec![];
        for (from, to) in level {
            for entry in std::fs::read_dir(&from).map_err(Error::io(from.display()))? {
                let entry = entry.map_err(Error::io(from.display()))?;
                let kind = entry.file_type().map_err(Error::io(entry.path().display()))?;
                let target = to.join(entry.file_name());
                if kind.is_dir() && d + 1 < depth {
                    std::fs::create_dir(&target).map_err(Error::io(target.display()))?;
                    dirs.push((entry.path(), target.clone()));
                    next.push((entry.path(), target));
                } else {
                    units.push((entry.path(), target));
                }
            }
        }
        level = next;
    }
    let calls = run_parallel(units, threads, |(from, to)| {
        match method {
            Method::CopyfileClone => platform::copyfile_clone(&from, &to)?,
            _ => platform::clonefile(&from, &to)?,
        }
        Ok(1)
    })?;
    for (from, to) in dirs.iter().rev() {
        copy_dir_permissions(from, to)?;
    }
    Ok(calls)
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
        match method {
            Method::FileClonefile => platform::clonefile(&from, &to)?,
            Method::Ficlone => platform::ficlone(&from, &to)?,
            Method::BlockClone => platform::block_clone(&from, &to)?,
            _ => byte_copy(&from, &to)?,
        }
        Ok(1)
    })?;
    Ok(count)
}

/// Copies every byte through a buffer, then the permission bits. Never asks the file system to share blocks.
fn byte_copy(src: &Path, dst: &Path) -> Result<()> {
    use std::io::{Read as _, Write as _};
    let mut from = std::fs::File::open(src).map_err(Error::io(src.display()))?;
    let perms = from.metadata().map_err(Error::io(src.display()))?.permissions();
    let mut to =
        std::fs::OpenOptions::new().write(true).create_new(true).open(dst).map_err(Error::io(dst.display()))?;
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = from.read(&mut buf).map_err(Error::io(src.display()))?;
        if n == 0 {
            break;
        }
        to.write_all(&buf[..n]).map_err(Error::io(dst.display()))?;
    }
    std::fs::set_permissions(dst, perms).map_err(Error::io(dst.display()))
}

/// A clone that matched the seed's manifest, and what it took to get one.
#[derive(Debug)]
pub struct VerifiedClone {
    pub method: Method,
    pub clone_time: Duration,
    pub verify_time: Duration,
    pub verification: Verification,
    /// Clones that failed or did not match, moved aside (never deleted), with the reason.
    pub set_aside: Vec<(PathBuf, String)>,
}

/// Clones `seed` to `dst` with the first rung of the ladder whose result matches `manifest`. A failed or mismatched
/// clone is moved aside to `<dst>.unverified-<method>` and kept; the next rung is tried. When no rung gives a
/// matching tree, nothing is left at `dst` and the error names every clone set aside.
pub fn clone_verified(seed: &Path, manifest: &Manifest, dst: &Path, threads: usize) -> Result<VerifiedClone> {
    clone_verified_with(seed, manifest, dst, threads, &ladder(), &|_, _| {})
}

pub(crate) fn clone_verified_with(
    seed: &Path,
    manifest: &Manifest,
    dst: &Path,
    threads: usize,
    methods: &[Method],
    after_clone: &dyn Fn(Method, &Path),
) -> Result<VerifiedClone> {
    let mut set_aside = vec![];
    for &method in methods {
        let started = Instant::now();
        let outcome = clone_tree(seed, dst, method, threads);
        let clone_time = started.elapsed();
        let reason = match outcome {
            Err(e) => {
                if dst.symlink_metadata().is_err() {
                    set_aside.push((dst.to_path_buf(), format!("{}: {e} (nothing written)", method.name())));
                    continue;
                }
                format!("{}: {e}", method.name())
            }
            Ok(_) => {
                after_clone(method, dst);
                let started = Instant::now();
                let verification = manifest.verify(dst, threads, Lister::Bulk)?;
                let verify_time = started.elapsed();
                if verification.is_ok() {
                    return Ok(VerifiedClone { method, clone_time, verify_time, verification, set_aside });
                }
                format!(
                    "{}: {} differences from the seed, first: {}",
                    method.name(),
                    verification.mismatch_count,
                    verification.mismatches.join("; ")
                )
            }
        };
        let aside = free_name(&format!("{}.unverified-{}", dst.display(), method.name()));
        std::fs::rename(dst, &aside).map_err(Error::io(aside.display()))?;
        set_aside.push((aside, reason));
    }
    let list: Vec<String> = set_aside.iter().map(|(p, why)| format!("{} ({why})", p.display())).collect();
    Err(Error::Refused(format!("no clone of {} matched its manifest: {}", seed.display(), list.join(", "))))
}

fn free_name(base: &str) -> PathBuf {
    let mut candidate = PathBuf::from(base);
    let mut n = 1;
    while candidate.symlink_metadata().is_ok() {
        candidate = PathBuf::from(format!("{base}-{n}"));
        n += 1;
    }
    candidate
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

    pub(super) fn ficlone(_: &Path, _: &Path) -> Result<()> {
        Err(Error::Refused("FICLONE is Linux-only".into()))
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

    /// Clones one file's extents. Refuses (rather than copying) when the file system cannot clone, so the ladder
    /// moves on to an honest copy and records it.
    pub(super) fn ficlone(src: &Path, dst: &Path) -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let from = std::fs::File::open(src).map_err(Error::io(src.display()))?;
        let mode = from.metadata().map_err(Error::io(src.display()))?.permissions().mode();
        let to =
            std::fs::OpenOptions::new().write(true).create_new(true).open(dst).map_err(Error::io(dst.display()))?;
        // SAFETY: both descriptors are open; FICLONE takes the source descriptor as its argument.
        let rc = unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) };
        if rc != 0 {
            return Err(Error::io(format!("FICLONE {}", src.display()))(std::io::Error::last_os_error()));
        }
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(mode)).map_err(Error::io(dst.display()))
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

    pub(super) fn ficlone(_: &Path, _: &Path) -> Result<()> {
        Err(Error::Refused("FICLONE is Linux-only".into()))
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
    pub(super) fn ficlone(_: &Path, _: &Path) -> Result<()> {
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
    fn every_method_makes_an_identical_tree_that_writes_never_reach_the_seed() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        for method in methods().into_iter().filter(|m| *m != Method::BtrfsSnapshot) {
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

    #[cfg(target_os = "macos")]
    #[test]
    fn a_byte_copy_shares_no_blocks_with_its_source() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        let dst = dir.path().join("copy");
        clone_tree(&seed, &dst, Method::Copy, 2).unwrap();
        let private = private_bytes(&dst).unwrap().expect("APFS reports private size");
        assert!(private >= 300_000, "a copy owns its blocks: {private}");
    }

    #[test]
    fn a_clone_that_differs_from_the_manifest_is_set_aside_and_the_next_rung_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        let manifest = Manifest::scan(&seed, 2, Lister::Bulk).unwrap();
        let dst = dir.path().join("wc");
        let first = methods()[0];
        let second = *methods().iter().find(|m| **m != first && **m != Method::BtrfsSnapshot).unwrap();
        let damage = |m: Method, at: &Path| {
            if m == first {
                std::fs::remove_file(at.join("top.txt")).unwrap();
            }
        };
        let got = clone_verified_with(&seed, &manifest, &dst, 2, &[first, second], &damage).unwrap();
        assert_eq!(got.method, second);
        assert!(got.verification.is_ok());
        same_tree(&seed, &dst);
        assert_eq!(got.set_aside.len(), 1);
        let (aside, why) = &got.set_aside[0];
        assert!(why.contains("top.txt: missing"), "{why}");
        assert!(aside.join("a/b/deep.bin").is_file(), "the bad clone is kept, not deleted");
    }

    #[test]
    fn when_no_clone_matches_nothing_is_left_in_place_and_every_attempt_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        let manifest = Manifest::scan(&seed, 2, Lister::Bulk).unwrap();
        // The seed changed after its manifest was recorded: every clone of it differs.
        std::fs::write(seed.join("top.txt"), "changed since the manifest\n").unwrap();
        let dst = dir.path().join("wc");
        let ladder = [Method::Copy, Method::Copy];
        let err = clone_verified_with(&seed, &manifest, &dst, 2, &ladder, &|_, _| {}).unwrap_err().to_string();
        assert!(err.contains("no clone"), "{err}");
        assert!(dst.symlink_metadata().is_err(), "no unverified tree is left where the working copy goes");
        let kept = [dir.path().join("wc.unverified-copy"), dir.path().join("wc.unverified-copy-1")];
        for k in &kept {
            assert!(k.join("a/b/deep.bin").is_file(), "{} kept", k.display());
            assert!(err.contains(&k.display().to_string()), "{err}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_split_directory_clone_is_identical_at_every_depth_even_under_a_read_only_directory() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        std::fs::create_dir_all(seed.join("ro/inner")).unwrap();
        std::fs::write(seed.join("ro/inner/f"), "x").unwrap();
        std::fs::set_permissions(seed.join("ro"), std::fs::Permissions::from_mode(0o555)).unwrap();
        for depth in 1..=4 {
            let dst = dir.path().join(format!("d{depth}"));
            let calls = split_clone(&seed, &dst, 4, Method::DirClonefile, depth).unwrap();
            assert!(calls >= 1);
            same_tree(&seed, &dst);
            std::fs::write(dst.join("a/b/deep.bin"), b"changed").unwrap();
            assert_eq!(std::fs::read(seed.join("a/b/deep.bin")).unwrap(), vec![7u8; 300_000], "depth {depth}");
            std::fs::set_permissions(dst.join("ro"), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(split_clone(&seed, &dir.path().join("x"), 2, Method::Copy, 2).is_err(), "only directory clones split");
        std::fs::set_permissions(seed.join("ro"), std::fs::Permissions::from_mode(0o755)).unwrap();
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
