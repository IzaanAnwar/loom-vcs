//! What a `stat` says of an entry, in the terms loom compares.

/// A time with nanoseconds, as the file system keeps it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Time {
    pub sec: i64,
    pub nsec: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Dir,
    File,
    Symlink,
    /// A device, a pipe or a socket: never opened.
    Special,
}

/// An entry's stat. Two stats of a file are equal only if nothing wrote to it, renamed it in or changed its mode in
/// between, as far as the file system records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stat {
    pub kind: Kind,
    /// Permission bits only.
    pub mode: u32,
    pub size: u64,
    pub ino: u64,
    pub dev: u64,
    /// The mount the entry is reached through: on Linux its mount id, since a bind mount shares its source's device;
    /// elsewhere its device, as only root can bind-mount there. Two entries on different mounts are never one tree.
    pub mount: u64,
    pub mtime: Time,
    pub ctime: Time,
    /// 512-byte blocks allocated, shared with clones or not.
    pub blocks: u64,
    /// Names the entry has: more than one means removing this one frees none of its bytes.
    pub nlink: u64,
}

impl Time {
    /// Nanoseconds since the Unix epoch.
    pub fn nanos(self) -> i128 {
        i128::from(self.sec) * 1_000_000_000 + i128::from(self.nsec)
    }
}

// libc's field types differ between macOS and Linux, so a conversion one needs is a no-op on the other.
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
impl From<&libc::stat> for Stat {
    fn from(st: &libc::stat) -> Self {
        Stat {
            kind: kind_of(st.st_mode),
            mode: u32::from(st.st_mode) & 0o7777,
            size: st.st_size as u64,
            ino: st.st_ino,
            dev: st.st_dev as u64,
            mount: st.st_dev as u64,
            mtime: Time { sec: st.st_mtime, nsec: st.st_mtime_nsec },
            ctime: Time { sec: st.st_ctime, nsec: st.st_ctime_nsec },
            blocks: st.st_blocks as u64,
            nlink: u64::from(st.st_nlink),
        }
    }
}

impl From<&std::fs::Metadata> for Stat {
    fn from(m: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Stat {
            kind: kind_of(m.mode() as libc::mode_t),
            mode: m.mode() & 0o7777,
            size: m.size(),
            ino: m.ino(),
            dev: m.dev(),
            mount: m.dev(),
            mtime: Time { sec: m.mtime(), nsec: m.mtime_nsec() },
            ctime: Time { sec: m.ctime(), nsec: m.ctime_nsec() },
            blocks: m.blocks(),
            nlink: m.nlink(),
        }
    }
}

pub(super) fn kind_of(mode: libc::mode_t) -> Kind {
    match mode & libc::S_IFMT {
        libc::S_IFDIR => Kind::Dir,
        libc::S_IFREG => Kind::File,
        libc::S_IFLNK => Kind::Symlink,
        _ => Kind::Special,
    }
}
