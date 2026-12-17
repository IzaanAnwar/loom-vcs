//! A seed's manifest: every entry's kind, size, mode and link target, recorded once when the seed is built, so a fresh
//! clone can be checked against it.
//!
//! Directory clones are verified because `clonefile(2)` on a directory is discouraged by its own manual: a clone that
//! silently drops or alters entries would hand an agent a wrong tree. The check compares every entry's metadata and
//! the content of a fixed 1% sample of files. On macOS the walk lists each directory with one `getattrlistbulk(2)`
//! call per buffer instead of a `stat` per entry, and walks directories in parallel.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Condvar, Mutex};

use blake2::{Blake2b512, Digest as _};

use crate::error::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    /// Sockets, fifos and devices: recorded so a difference is seen, never cloned specially.
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub kind: Kind,
    /// Length in bytes for files and symlinks; 0 for directories.
    pub size: u64,
    /// Permission bits (`0o7777`).
    pub mode: u32,
    pub link: Option<Vec<u8>>,
    /// Content hash, for files in the 1% sample only.
    pub sample: Option<[u8; 32]>,
}

/// Every directory of a tree with its entries sorted by name. Paths are relative, `/`-separated bytes; the root is
/// the empty path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub root_mode: u32,
    pub dirs: HashMap<Vec<u8>, Vec<Entry>>,
}

/// How directories are listed. `Bulk` is the production lister; `Portable` is `read_dir` plus `lstat`, kept to
/// cross-check `Bulk` and to measure against it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lister {
    Bulk,
    Portable,
}

/// What a verification found. A clone is good only when `mismatches` is empty.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verification {
    pub entries: u64,
    pub dirs: u64,
    pub sampled: u64,
    /// The first [`MAX_REPORTED`] differences, as `path: what`.
    pub mismatches: Vec<String>,
    pub mismatch_count: u64,
}

impl Verification {
    pub fn is_ok(&self) -> bool {
        self.mismatch_count == 0
    }
}

pub const MAX_REPORTED: usize = 20;

/// Whether a file's content is hashed into the manifest. Fixed by path, so the seed and every clone agree on the
/// sample without storing it separately.
pub fn is_sampled(rel_path: &[u8]) -> bool {
    crc32fast::hash(rel_path) % 100 == 0
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        name.to_vec()
    } else {
        let mut p = Vec::with_capacity(dir.len() + 1 + name.len());
        p.extend_from_slice(dir);
        p.push(b'/');
        p.extend_from_slice(name);
        p
    }
}

fn shown(path: &[u8]) -> String {
    if path.is_empty() { ".".into() } else { String::from_utf8_lossy(path).into_owned() }
}

#[cfg(unix)]
fn abs(root: &Path, rel: &[u8]) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStrExt as _;
    if rel.is_empty() { root.to_path_buf() } else { root.join(std::ffi::OsStr::from_bytes(rel)) }
}

#[cfg(not(unix))]
fn abs(root: &Path, rel: &[u8]) -> std::path::PathBuf {
    if rel.is_empty() { root.to_path_buf() } else { root.join(String::from_utf8_lossy(rel).as_ref()) }
}

fn hash_file(path: &Path) -> Result<[u8; 32]> {
    let bytes = std::fs::read(path).map_err(Error::io(path.display()))?;
    let digest = Blake2b512::digest(&bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..32]);
    Ok(out)
}

fn mode_of(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        if meta.permissions().readonly() { 0o444 } else { 0o644 }
    }
}

/// Lists one directory: every entry with kind, size, mode and (for symlinks) the link target. Order is unspecified.
fn list(dir: &Path, lister: Lister) -> Result<Vec<Entry>> {
    match lister {
        #[cfg(target_os = "macos")]
        Lister::Bulk => bulk::list(dir),
        #[cfg(not(target_os = "macos"))]
        Lister::Bulk => list_portable(dir),
        Lister::Portable => list_portable(dir),
    }
}

fn list_portable(dir: &Path) -> Result<Vec<Entry>> {
    let mut out = vec![];
    for entry in std::fs::read_dir(dir).map_err(Error::io(dir.display()))? {
        let entry = entry.map_err(Error::io(dir.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(Error::io(path.display()))?;
        let ft = meta.file_type();
        let kind = if ft.is_dir() {
            Kind::Dir
        } else if ft.is_symlink() {
            Kind::Symlink
        } else if ft.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let link = if kind == Kind::Symlink {
            let target = std::fs::read_link(&path).map_err(Error::io(path.display()))?;
            Some(os_bytes(target.as_os_str()))
        } else {
            None
        };
        let size = match kind {
            Kind::Dir => 0,
            Kind::Symlink => link.as_ref().map_or(0, |l| l.len() as u64),
            _ => meta.len(),
        };
        out.push(Entry {
            name: os_bytes(&entry.file_name()),
            kind,
            size,
            mode: mode_of(&meta),
            link,
            sample: None,
        });
    }
    Ok(out)
}

#[cfg(unix)]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    std::os::unix::ffi::OsStrExt::as_bytes(s).to_vec()
}

#[cfg(not(unix))]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().into_owned().into_bytes()
}

/// Walks `root` breadth-first on `threads` threads. `visit` gets each directory's relative path and its listing, and
/// returns the relative paths of the subdirectories to descend into.
fn walk<F>(root: &Path, threads: usize, lister: Lister, visit: F) -> Result<()>
where
    F: Fn(&[u8], Vec<Entry>) -> Result<Vec<Vec<u8>>> + Sync,
{
    struct Queue {
        todo: Vec<Vec<u8>>,
        busy: usize,
        failed: Option<Error>,
    }
    let queue = Mutex::new(Queue { todo: vec![vec![]], busy: 0, failed: None });
    let ready = Condvar::new();
    std::thread::scope(|s| {
        for _ in 0..threads.max(1) {
            s.spawn(|| {
                loop {
                    let rel = {
                        let mut q = queue.lock().expect("walk queue");
                        loop {
                            if q.failed.is_some() {
                                return;
                            }
                            if let Some(rel) = q.todo.pop() {
                                q.busy += 1;
                                break rel;
                            }
                            if q.busy == 0 {
                                ready.notify_all();
                                return;
                            }
                            q = ready.wait(q).expect("walk queue");
                        }
                    };
                    let result = list(&abs(root, &rel), lister).and_then(|entries| visit(&rel, entries));
                    let mut q = queue.lock().expect("walk queue");
                    q.busy -= 1;
                    match result {
                        Ok(children) => q.todo.extend(children),
                        Err(e) => {
                            if q.failed.is_none() {
                                q.failed = Some(e);
                            }
                        }
                    }
                    ready.notify_all();
                }
            });
        }
    });
    match queue.into_inner().expect("walk queue").failed {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

impl Manifest {
    /// Records `root`'s tree, hashing the content of the sampled files.
    pub fn scan(root: &Path, threads: usize, lister: Lister) -> Result<Manifest> {
        let meta = std::fs::symlink_metadata(root).map_err(Error::io(root.display()))?;
        if !meta.is_dir() {
            return Err(Error::NotFound(format!("{} is not a directory", root.display())));
        }
        let dirs = Mutex::new(HashMap::new());
        walk(root, threads, lister, |rel, mut entries| {
            entries.sort_by(|a, b| a.name.cmp(&b.name));
            let mut children = vec![];
            for e in &mut entries {
                let path = join(rel, &e.name);
                if e.kind == Kind::File && is_sampled(&path) {
                    e.sample = Some(hash_file(&abs(root, &path))?);
                }
                if e.kind == Kind::Dir {
                    children.push(path);
                }
            }
            dirs.lock().expect("manifest dirs").insert(rel.to_vec(), entries);
            Ok(children)
        })?;
        Ok(Manifest { root_mode: mode_of(&meta), dirs: dirs.into_inner().expect("manifest dirs") })
    }

    pub fn entry_count(&self) -> u64 {
        self.dirs.values().map(|v| v.len() as u64).sum()
    }

    /// Checks the tree at `root` against this manifest: every directory's entries by name, kind, size, mode and link
    /// target, and the content of the sampled files.
    pub fn verify(&self, root: &Path, threads: usize, lister: Lister) -> Result<Verification> {
        let meta = std::fs::symlink_metadata(root).map_err(Error::io(root.display()))?;
        let report = Mutex::new(Verification::default());
        let note = |r: &mut Verification, path: &[u8], what: &str| {
            r.mismatch_count += 1;
            if r.mismatches.len() < MAX_REPORTED {
                r.mismatches.push(format!("{}: {what}", shown(path)));
            }
        };
        if !meta.is_dir() {
            let mut r = report.into_inner().expect("report");
            note(&mut r, b"", "not a directory");
            return Ok(r);
        }
        if mode_of(&meta) != self.root_mode {
            note(&mut report.lock().expect("report"), b"", "mode differs");
        }
        walk(root, threads, lister, |rel, mut actual| {
            actual.sort_by(|a, b| a.name.cmp(&b.name));
            let mut found = vec![];
            let mut children = vec![];
            let mut sampled = 0u64;
            let empty = vec![];
            let expected = self.dirs.get(rel).unwrap_or(&empty);
            let (mut i, mut j) = (0, 0);
            while i < expected.len() || j < actual.len() {
                let order = match (expected.get(i), actual.get(j)) {
                    (Some(e), Some(a)) => e.name.cmp(&a.name),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    _ => std::cmp::Ordering::Greater,
                };
                match order {
                    std::cmp::Ordering::Less => {
                        found.push((join(rel, &expected[i].name), "missing".to_string()));
                        i += 1;
                    }
                    std::cmp::Ordering::Greater => {
                        found.push((join(rel, &actual[j].name), "not in the seed".to_string()));
                        j += 1;
                    }
                    std::cmp::Ordering::Equal => {
                        let (e, a) = (&expected[i], &actual[j]);
                        let path = join(rel, &e.name);
                        if e.kind != a.kind {
                            found.push((path, format!("kind {:?} instead of {:?}", a.kind, e.kind)));
                        } else {
                            if e.kind != Kind::Dir && e.size != a.size {
                                found.push((path.clone(), format!("size {} instead of {}", a.size, e.size)));
                            }
                            // A symlink's own mode is whatever the umask gave it and nothing reads it.
                            if e.kind != Kind::Symlink && e.mode != a.mode {
                                found.push((path.clone(), format!("mode {:o} instead of {:o}", a.mode, e.mode)));
                            }
                            if e.link != a.link {
                                found.push((path.clone(), "link target differs".to_string()));
                            }
                            if let Some(want) = e.sample {
                                sampled += 1;
                                if hash_file(&abs(root, &path))? != want {
                                    found.push((path.clone(), "content differs".to_string()));
                                }
                            }
                            if e.kind == Kind::Dir {
                                children.push(path);
                            }
                        }
                        i += 1;
                        j += 1;
                    }
                }
            }
            let mut r = report.lock().expect("report");
            r.dirs += 1;
            r.entries += actual.len() as u64;
            r.sampled += sampled;
            for (path, what) in found {
                note(&mut r, &path, &what);
            }
            Ok(children)
        })?;
        let r = report.into_inner().expect("report");
        Ok(r)
    }

    /// A self-checking binary form, so a seed's manifest can be stored beside it and read back at each clone.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64 + self.entry_count() as usize * 48);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.root_mode.to_le_bytes());
        let mut dirs: Vec<_> = self.dirs.iter().collect();
        dirs.sort_by(|a, b| a.0.cmp(b.0));
        out.extend_from_slice(&(dirs.len() as u64).to_le_bytes());
        for (path, entries) in dirs {
            put_bytes(&mut out, path);
            out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
            for e in entries {
                put_bytes(&mut out, &e.name);
                out.push(match e.kind {
                    Kind::File => 0,
                    Kind::Dir => 1,
                    Kind::Symlink => 2,
                    Kind::Other => 3,
                });
                out.extend_from_slice(&e.size.to_le_bytes());
                out.extend_from_slice(&e.mode.to_le_bytes());
                match &e.link {
                    Some(l) => {
                        out.push(1);
                        put_bytes(&mut out, l);
                    }
                    None => out.push(0),
                }
                match &e.sample {
                    Some(h) => {
                        out.push(1);
                        out.extend_from_slice(h);
                    }
                    None => out.push(0),
                }
            }
        }
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Manifest> {
        let bad = |why: &str| Error::Refused(format!("manifest is damaged: {why}"));
        if bytes.len() < MAGIC.len() + 4 {
            return Err(bad("too short"));
        }
        let (body, crc) = bytes.split_at(bytes.len() - 4);
        if crc32fast::hash(body) != u32::from_le_bytes(crc.try_into().expect("4 bytes")) {
            return Err(bad("checksum mismatch"));
        }
        let mut r = Reader { b: body, at: 0 };
        if r.take(MAGIC.len()).ok_or_else(|| bad("truncated"))? != MAGIC {
            return Err(bad("unknown format"));
        }
        let root_mode = r.u32().ok_or_else(|| bad("truncated"))?;
        let ndirs = r.u64().ok_or_else(|| bad("truncated"))?;
        let mut dirs = HashMap::new();
        for _ in 0..ndirs {
            let path = r.bytes().ok_or_else(|| bad("truncated"))?;
            let n = r.u64().ok_or_else(|| bad("truncated"))?;
            let mut entries = Vec::with_capacity(n.min(1 << 16) as usize);
            for _ in 0..n {
                let name = r.bytes().ok_or_else(|| bad("truncated"))?;
                let kind = match r.u8().ok_or_else(|| bad("truncated"))? {
                    0 => Kind::File,
                    1 => Kind::Dir,
                    2 => Kind::Symlink,
                    3 => Kind::Other,
                    _ => return Err(bad("unknown entry kind")),
                };
                let size = r.u64().ok_or_else(|| bad("truncated"))?;
                let mode = r.u32().ok_or_else(|| bad("truncated"))?;
                let link = match r.u8().ok_or_else(|| bad("truncated"))? {
                    0 => None,
                    1 => Some(r.bytes().ok_or_else(|| bad("truncated"))?),
                    _ => return Err(bad("bad link flag")),
                };
                let sample = match r.u8().ok_or_else(|| bad("truncated"))? {
                    0 => None,
                    1 => Some(r.take(32).ok_or_else(|| bad("truncated"))?.try_into().expect("32 bytes")),
                    _ => return Err(bad("bad sample flag")),
                };
                entries.push(Entry { name, kind, size, mode, link, sample });
            }
            dirs.insert(path, entries);
        }
        if r.at != body.len() {
            return Err(bad("trailing bytes"));
        }
        Ok(Manifest { root_mode, dirs })
    }
}

const MAGIC: &[u8] = b"loom-vcs seed manifest 1\n";

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let end = self.at.checked_add(n)?;
        let s = self.b.get(self.at..end)?;
        self.at = end;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|s| s[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|s| u32::from_le_bytes(s.try_into().expect("4 bytes")))
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|s| u64::from_le_bytes(s.try_into().expect("8 bytes")))
    }
    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        self.take(n).map(<[u8]>::to_vec)
    }
}

#[cfg(target_os = "macos")]
mod bulk {
    use std::os::fd::AsRawFd as _;
    use std::path::Path;

    use super::{Entry, Kind};
    use crate::error::{Error, Result};

    /// From `<sys/attr.h>`; libc does not export it. Placed right after the returned-attributes set when present.
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;
    const BUF: usize = 256 * 1024;

    fn read_u32(buf: &[u8], at: usize) -> u32 {
        u32::from_ne_bytes(buf[at..at + 4].try_into().expect("4 bytes"))
    }

    fn read_i64(buf: &[u8], at: usize) -> i64 {
        i64::from_ne_bytes(buf[at..at + 8].try_into().expect("8 bytes"))
    }

    /// One directory through `getattrlistbulk(2)`: name, type, permission bits and data length per entry, many
    /// entries per system call. Link targets need one `readlinkat` per symlink.
    pub(super) fn list(dir: &Path) -> Result<Vec<Entry>> {
        let handle = std::fs::File::open(dir).map_err(Error::io(dir.display()))?;
        let fd = handle.as_raw_fd();
        let mut attrs = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS
                | libc::ATTR_CMN_NAME
                | ATTR_CMN_ERROR
                | libc::ATTR_CMN_OBJTYPE
                | libc::ATTR_CMN_ACCESSMASK,
            volattr: 0,
            dirattr: 0,
            fileattr: libc::ATTR_FILE_DATALENGTH,
            forkattr: 0,
        };
        let mut buf = vec![0u8; BUF];
        let mut out = vec![];
        loop {
            // SAFETY: `fd` is an open directory, `attrs` a valid attrlist and `buf` writable for its length.
            let n = unsafe {
                libc::getattrlistbulk(fd, (&raw mut attrs).cast(), buf.as_mut_ptr().cast(), buf.len(), 0)
            };
            if n < 0 {
                return Err(Error::io(format!("getattrlistbulk {}", dir.display()))(std::io::Error::last_os_error()));
            }
            if n == 0 {
                break;
            }
            let mut at = 0usize;
            for _ in 0..n {
                let len = read_u32(&buf, at) as usize;
                let mut field = at + 4;
                let returned = [0, 1, 2, 3, 4].map(|k| read_u32(&buf, field + 4 * k));
                field += 20;
                let (common, file) = (returned[0], returned[3]);
                if common & ATTR_CMN_ERROR != 0 {
                    let err = read_u32(&buf, field);
                    field += 4;
                    if err != 0 {
                        return Err(Error::io(format!("listing an entry of {}", dir.display()))(
                            std::io::Error::from_raw_os_error(err as i32),
                        ));
                    }
                }
                let mut name = vec![];
                if common & libc::ATTR_CMN_NAME != 0 {
                    let offset = read_u32(&buf, field) as i32;
                    let length = read_u32(&buf, field + 4) as usize;
                    let start = (field as isize + offset as isize) as usize;
                    // The length counts the terminating NUL.
                    name = buf[start..start + length.saturating_sub(1)].to_vec();
                    field += 8;
                }
                let mut objtype = 0;
                if common & libc::ATTR_CMN_OBJTYPE != 0 {
                    objtype = read_u32(&buf, field);
                    field += 4;
                }
                let mut mode = 0;
                if common & libc::ATTR_CMN_ACCESSMASK != 0 {
                    mode = read_u32(&buf, field) & 0o7777;
                    field += 4;
                }
                let mut size = 0u64;
                if file & libc::ATTR_FILE_DATALENGTH != 0 {
                    size = u64::try_from(read_i64(&buf, field)).unwrap_or(0);
                }
                let kind = match objtype {
                    VREG => Kind::File,
                    VDIR => Kind::Dir,
                    VLNK => Kind::Symlink,
                    _ => Kind::Other,
                };
                let link = if kind == Kind::Symlink { Some(read_link_at(fd, &name, dir)?) } else { None };
                if kind == Kind::Dir {
                    size = 0;
                } else if let Some(l) = &link {
                    size = l.len() as u64;
                }
                out.push(Entry { name, kind, size, mode, link, sample: None });
                at += len;
            }
        }
        Ok(out)
    }

    fn read_link_at(fd: i32, name: &[u8], dir: &Path) -> Result<Vec<u8>> {
        let c = std::ffi::CString::new(name)
            .map_err(|_| Error::Refused(format!("an entry of {} has a NUL byte", dir.display())))?;
        let mut cap = 1024usize;
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `fd` is an open directory, `c` a NUL-terminated name and `buf` writable for `cap` bytes.
            let n = unsafe { libc::readlinkat(fd, c.as_ptr(), buf.as_mut_ptr().cast(), cap) };
            if n < 0 {
                return Err(Error::io(format!("readlink in {}", dir.display()))(std::io::Error::last_os_error()));
            }
            let n = n as usize;
            if n < cap {
                buf.truncate(n);
                return Ok(buf);
            }
            cap *= 4;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("a/b/c")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join("top.txt"), "top\n").unwrap();
        std::fs::write(root.join("a/b/deep.bin"), vec![7u8; 30_000]).unwrap();
        for i in 0..300 {
            std::fs::write(root.join(format!("a/b/c/f{i}.txt")), format!("file {i}\n")).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(root.join("a/run.sh"), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(root.join("a/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
            std::os::unix::fs::symlink("top.txt", root.join("link")).unwrap();
            std::os::unix::fs::symlink("../../top.txt", root.join("a/b/up")).unwrap();
        }
    }

    fn sampled_file_name() -> String {
        (0..300).map(|i| format!("a/b/c/f{i}.txt")).find(|p| is_sampled(p.as_bytes())).expect("one of 300 is sampled")
    }

    #[test]
    fn the_bulk_lister_records_exactly_what_read_dir_and_lstat_see() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let bulk = Manifest::scan(dir.path(), 4, Lister::Bulk).unwrap();
        let portable = Manifest::scan(dir.path(), 1, Lister::Portable).unwrap();
        assert_eq!(bulk, portable);
        assert_eq!(bulk.dirs.len(), 5, "root, a, a/b, a/b/c, empty");
        let root = &bulk.dirs[&b"".to_vec()];
        let link = root.iter().find(|e| e.name == b"link").unwrap();
        assert_eq!((link.kind, link.link.as_deref()), (Kind::Symlink, Some(&b"top.txt"[..])));
        let deep = bulk.dirs[&b"a/b".to_vec()].iter().find(|e| e.name == b"deep.bin").unwrap();
        assert_eq!((deep.kind, deep.size), (Kind::File, 30_000));
        #[cfg(unix)]
        {
            let run = bulk.dirs[&b"a".to_vec()].iter().find(|e| e.name == b"run.sh").unwrap();
            assert_eq!(run.mode, 0o755);
        }
        let samples = bulk.dirs.values().flatten().filter(|e| e.sample.is_some()).count();
        assert!(samples >= 1, "about 1% of files carry a content hash");
    }

    #[test]
    fn an_identical_tree_verifies_with_both_listers() {
        let dir = tempfile::tempdir().unwrap();
        let (seed, copy) = (dir.path().join("seed"), dir.path().join("copy"));
        tree(&seed);
        tree(&copy);
        let m = Manifest::scan(&seed, 4, Lister::Bulk).unwrap();
        for lister in [Lister::Bulk, Lister::Portable] {
            let v = m.verify(&copy, 4, lister).unwrap();
            assert!(v.is_ok(), "{:?}", v.mismatches);
            assert_eq!(v.entries, m.entry_count());
            assert_eq!(v.dirs, 5);
            assert!(v.sampled >= 1);
        }
    }

    #[test]
    fn verification_reports_every_kind_of_difference() {
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        tree(&seed);
        let m = Manifest::scan(&seed, 4, Lister::Bulk).unwrap();
        let sampled = sampled_file_name();
        type Damage = fn(&Path, &str);
        let cases: Vec<(&str, Damage, &str)> = vec![
            ("size", |r, _| std::fs::write(r.join("top.txt"), "longer\n").unwrap(), "top.txt: size"),
            ("missing", |r, _| std::fs::remove_file(r.join("a/b/deep.bin")).unwrap(), "a/b/deep.bin: missing"),
            ("extra", |r, _| std::fs::write(r.join("a/b/c/new"), "x").unwrap(), "a/b/c/new: not in the seed"),
            (
                "same-size content",
                |r, s| {
                    let p = r.join(s);
                    let mut b = std::fs::read(&p).unwrap();
                    b[0] ^= 1;
                    std::fs::write(p, b).unwrap();
                },
                "content differs",
            ),
            (
                "kind",
                |r, _| {
                    std::fs::remove_dir(r.join("empty")).unwrap();
                    std::fs::write(r.join("empty"), "").unwrap();
                },
                "empty: kind",
            ),
            #[cfg(unix)]
            (
                "mode",
                |r, _| {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(r.join("a/run.sh"), std::fs::Permissions::from_mode(0o644)).unwrap();
                },
                "a/run.sh: mode 644 instead of 755",
            ),
            #[cfg(unix)]
            (
                "link",
                |r, _| {
                    std::fs::remove_file(r.join("link")).unwrap();
                    std::os::unix::fs::symlink("tOp.txt", r.join("link")).unwrap();
                },
                "link: link target differs",
            ),
        ];
        for (name, damage, expect) in cases {
            let copy = dir.path().join(format!("copy-{}", name.replace(' ', "-")));
            tree(&copy);
            damage(&copy, &sampled);
            for lister in [Lister::Bulk, Lister::Portable] {
                let v = m.verify(&copy, 3, lister).unwrap();
                assert!(!v.is_ok(), "{name} with {lister:?} went unseen");
                assert!(v.mismatches.iter().any(|x| x.contains(expect)), "{name}: {:?}", v.mismatches);
            }
        }
    }

    #[test]
    fn a_manifest_round_trips_and_a_damaged_one_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        tree(dir.path());
        let m = Manifest::scan(dir.path(), 2, Lister::Bulk).unwrap();
        let bytes = m.encode();
        assert_eq!(Manifest::decode(&bytes).unwrap(), m);
        for at in [0, bytes.len() / 2, bytes.len() - 1] {
            let mut bad = bytes.clone();
            bad[at] ^= 0x40;
            assert!(Manifest::decode(&bad).is_err(), "flipped byte {at} accepted");
        }
        assert!(Manifest::decode(&bytes[..bytes.len() - 9]).is_err());
    }
}
