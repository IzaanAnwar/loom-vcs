//! Making writes survive a power cut.
//!
//! The rule: a file gets its name in the store only after its content is flushed, so a name found there means the
//! content is there too, whoever wrote it. jj and gix flush neither objects nor refs, so they write both into a
//! private git directory (`incoming`). `Durability::place_written` moves them into the store, each under its own name:
//! content first, then the objects, then the refs that name them. An object already in the store under its name is
//! read back and its hash checked before it is relied on: a power cut can leave a name with no or part of its content.
//! One that fails is replaced by the write's own copy, never trusted. `git` flushes what it writes before naming it
//! once it is told to (`git_cmd`), and jj does the same for its operations, metadata tables and index.
//!
//! A name is an entry of its directory, and stays only once that is flushed. A process flushes the directory of every
//! object it relies on, also of one it found there: whoever named it may have been killed before doing so.
//!
//! On Apple storage `fsync` only hands data to the drive, which may still lose or reorder it. `order` makes everything
//! before it reach the disk before anything after it, and one `barrier` (`F_FULLFSYNC`) makes all of it durable. On
//! Linux `fsync` already reaches stable storage and both are free.

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use super::incoming::Incoming;
use super::keep::KEEP_PREFIX;
use super::provenance::ProvenanceLog;
use crate::error::{Error, Result};
use crate::fault::{Flushed, journal_flush, kill_point};

#[cfg(unix)]
fn fsync(path: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    let file = File::open(path)?;
    // Plain fsync, not std's `sync_all`: on Apple targets that issues a full drive flush per file.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// Windows flushes only through a handle opened for writing, and refuses one for a read-only file, which is how git
/// leaves packs and objects. The attribute is lifted for the open and put back.
#[cfg(not(unix))]
fn fsync(path: &Path) -> std::io::Result<()> {
    let open = || File::options().write(true).open(path);
    let permissions = std::fs::metadata(path)?.permissions();
    if !permissions.readonly() {
        return open()?.sync_all();
    }
    let mut writable = permissions.clone();
    #[allow(clippy::permissions_set_readonly_false)]
    writable.set_readonly(false);
    std::fs::set_permissions(path, writable)?;
    let opened = open();
    std::fs::set_permissions(path, permissions)?;
    opened?.sync_all()
}

/// Flushes one file's contents.
pub(crate) fn sync_file(path: &Path) -> Result<()> {
    fsync(path).map_err(Error::io(path.display()))?;
    journal_flush(Flushed::File, path);
    Ok(())
}

/// Whether `done` worked; a file that is not there counts as nothing to do.
fn if_present<T>(done: Result<T>) -> Result<()> {
    match done {
        Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(()),
        done => done.map(drop),
    }
}

/// Flushes a directory's entries, so files created or removed in it stay created or removed. When the directory
/// itself is gone (git removes a ref directory with its last ref), that is an entry of the nearest one above that
/// still exists, which is flushed instead.
pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    let path = {
        let mut dir = path;
        loop {
            match (fsync(dir), dir.parent()) {
                (Ok(()), _) => break dir,
                (Err(e), Some(parent)) if e.kind() == ErrorKind::NotFound && !parent.as_os_str().is_empty() => {
                    dir = parent;
                }
                (Err(e), _) => return Err(Error::io(dir.display())(e)),
            }
        }
    };
    journal_flush(Flushed::Dir, path);
    Ok(())
}

/// Tells the drive to write everything flushed so far, with the Apple command `command`.
#[cfg(target_vendor = "apple")]
fn drain(any_path_on_volume: &Path, command: libc::c_int) -> Result<()> {
    use std::os::fd::AsRawFd as _;
    let file = File::open(any_path_on_volume).map_err(Error::io(any_path_on_volume.display()))?;
    if unsafe { libc::fcntl(file.as_raw_fd(), command) } == 0 {
        return Ok(());
    }
    Err(Error::io(any_path_on_volume.display())(std::io::Error::last_os_error()))
}

/// Makes everything flushed so far reach the disk before anything written later.
pub(crate) fn order(any_path_on_volume: &Path) -> Result<()> {
    // Not every file system there knows the cheaper command.
    #[cfg(target_vendor = "apple")]
    drain(any_path_on_volume, libc::F_BARRIERFSYNC).or_else(|_| drain(any_path_on_volume, libc::F_FULLFSYNC))?;
    journal_flush(Flushed::Order, any_path_on_volume);
    Ok(())
}

/// Makes everything flushed so far durable.
pub(crate) fn barrier(any_path_on_volume: &Path) -> Result<()> {
    #[cfg(target_vendor = "apple")]
    drain(any_path_on_volume, libc::F_FULLFSYNC)?;
    journal_flush(Flushed::Barrier, any_path_on_volume);
    Ok(())
}

/// What was written into `incoming` and is not in the store yet, as paths in a git directory.
#[derive(Debug, Default)]
struct Written {
    /// In the order they were written, which puts an object after those it names.
    objects: Vec<PathBuf>,
    /// Each with the number it was listed under, which no placement changes: what a refused write forgets.
    refs: Vec<(u64, PathBuf)>,
    /// What either list holds. A process that stays open writes the same objects again and again without publishing.
    listed: HashSet<PathBuf>,
}

fn object_path(hex: &str) -> PathBuf {
    Path::new("objects").join(&hex[..2]).join(&hex[2..])
}

/// The gate every published operation passes: see the rule at the top of this module.
#[derive(Debug)]
pub(crate) struct Durability {
    root: PathBuf,
    git_dir: PathBuf,
    incoming: Incoming,
    written: Mutex<Written>,
    /// The number the next keep ref is listed under.
    next_ref: AtomicU64,
    /// Held for a whole flush, so a flush never returns while another is still moving files it took from `written`.
    flushing: Mutex<()>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Durability {
    pub(crate) fn new(root: &Path, git_dir: &Path, incoming: Incoming) -> Self {
        Self {
            root: root.to_path_buf(),
            git_dir: git_dir.to_path_buf(),
            incoming,
            written: Mutex::default(),
            next_ref: AtomicU64::new(0),
            flushing: Mutex::default(),
        }
    }

    /// Records an object jj wrote, or found in the store and relies on.
    pub(crate) fn object(&self, hex: &str) {
        let path = object_path(hex);
        let mut written = lock(&self.written);
        if written.listed.insert(path.clone()) {
            written.objects.push(path);
        }
    }

    /// Whether an object jj just wrote was new, and not in the store before. To be asked before `object` records it.
    pub(crate) fn is_unpublished(&self, hex: &str) -> bool {
        self.incoming.git_dir().join(object_path(hex)).exists()
    }

    /// Records the ref jj made so that git's garbage collection never removes a commit.
    pub(crate) fn keep_ref(&self, hex: &str) {
        let path = Path::new(KEEP_PREFIX).join(hex);
        let mut written = lock(&self.written);
        if written.listed.insert(path.clone()) {
            written.refs.push((self.next_ref.fetch_add(1, Ordering::Relaxed), path));
        }
    }

    /// The number the next keep ref is listed under: `forget_refs_since` drops what a refused write lists from it on.
    pub(crate) fn refs_mark(&self) -> u64 {
        let _written = lock(&self.written);
        self.next_ref.load(Ordering::Relaxed)
    }

    /// Drops the keep refs listed since `mark` and not placed yet, for a write that was never published: each would
    /// keep forever a commit nothing names. What is not listed is never placed, and the next process sets `incoming`
    /// aside. The name goes from `listed` too, so the same commit written again later lists its ref again and git's
    /// garbage collection never takes it.
    pub(crate) fn forget_refs_since(&self, mark: u64) {
        let written = &mut *lock(&self.written);
        let listed = &mut written.listed;
        written.refs.retain(|(number, path)| {
            let before = *number < mark;
            if !before {
                listed.remove(path);
            }
            before
        });
    }

    /// Makes sure of the names of every object in the store, for history this process relies on and did not write.
    pub(crate) fn flush_object_names(&self) -> Result<()> {
        let objects = self.git_dir.join("objects");
        for entry in std::fs::read_dir(&objects).map_err(Error::io(objects.display()))? {
            let entry = entry.map_err(Error::io(objects.display()))?;
            if entry.file_type().map_err(Error::io(entry.path().display()))?.is_dir() {
                sync_dir(&entry.path())?;
            }
        }
        sync_dir(&objects)?;
        order(&objects)
    }

    /// Moves `paths`, whose content is flushed, into the store and flushes the directories they are in. `intact` says
    /// whether a file under a name in a git directory holds what the name says: one already in the store that does not
    /// (another writer named it before a power cut took its content) is replaced by this write's copy when that one is
    /// whole, and refuses the write otherwise.
    fn place(&self, paths: &[PathBuf], intact: impl Fn(&Path, &Path) -> Result<bool>) -> Result<()> {
        let mut dirs = BTreeSet::new();
        for path in paths {
            let (from, to) = (self.incoming.git_dir().join(path), self.git_dir.join(path));
            dirs.extend(to.ancestors().skip(1).take_while(|dir| *dir != self.git_dir).map(Path::to_path_buf));
            loop {
                let moved = match to.exists() {
                    true if intact(&self.git_dir, path)? => std::fs::remove_file(&from),
                    true if from.exists() && intact(self.incoming.git_dir(), path)? => std::fs::rename(&from, &to),
                    true => return Err(damaged_object(path)),
                    false => std::fs::rename(&from, &to),
                };
                match moved {
                    Err(e) if e.kind() == ErrorKind::NotFound && from.exists() => {
                        // git removes a directory of refs with its last one, at any moment.
                        let dir = to.parent().expect("a directory above");
                        std::fs::create_dir_all(dir).map_err(Error::io(dir.display()))?;
                    }
                    done => break if_present(done.map_err(Error::io(to.display())))?,
                }
            }
        }
        kill_point("flush.moved");
        dirs.iter().try_for_each(|dir| sync_dir(dir))?;
        order(&self.git_dir)
    }

    /// Puts everything written so far into the store, for something outside it that is about to name it.
    pub(crate) fn settle(&self) -> Result<()> {
        if self.nothing_written() {
            return Ok(());
        }
        self.flush()
    }

    /// Whether no object or ref was written since the last placement.
    pub(crate) fn nothing_written(&self) -> bool {
        let _one = lock(&self.flushing);
        let written = lock(&self.written);
        written.objects.is_empty() && written.refs.is_empty()
    }

    fn place_all(&self, written: &Written) -> Result<()> {
        let refs: Vec<PathBuf> = written.refs.iter().map(|(_, path)| path.clone()).collect();
        for path in written.objects.iter().chain(&refs) {
            if_present(sync_file(&self.incoming.git_dir().join(path)))?;
        }
        if_present(sync_file(&self.root.join(ProvenanceLog::FILE)))?;
        order(&self.root)?;
        kill_point("flush.contents.after");
        // An object jj found in the store may be in a pack that a killed import left.
        sync_dir(&self.git_dir.join("objects/pack"))?;
        self.place(&written.objects, intact_object)?;
        kill_point("flush.objects.after");
        // A keep ref is named by the commit it holds, so one already there is the same.
        self.place(&refs, |_, _| Ok(true))
    }

    /// Puts everything written so far into the store under its names, flushed and ordered before anything written
    /// after, with no barrier of its own: the publisher's one barrier comes after the head that names it.
    pub(crate) fn place_written(&self) -> Result<()> {
        let _one = lock(&self.flushing);
        let written = std::mem::take(&mut *lock(&self.written));
        let done = self.place_all(&written);
        if done.is_err() {
            let mut now = lock(&self.written);
            now.objects.splice(0..0, written.objects);
            now.refs.splice(0..0, written.refs);
            now.listed.extend(written.listed);
        }
        done
    }

    /// As `place_written`, then durable when this returns, for a caller that names what was written outside a head.
    pub(crate) fn flush(&self) -> Result<()> {
        self.place_written()?;
        barrier(&self.root)
    }
}

/// Whether the loose object at `path` in `git_dir` reads and holds what its name says.
fn intact_object(git_dir: &Path, path: &Path) -> Result<bool> {
    let hex = object_hex(path);
    let id = gix::ObjectId::from_hex(hex.as_bytes())
        .map_err(|e| Error::Bug(format!("{} is not an object's path: {e}", path.display())))?;
    let store = gix::odb::loose::Store::at(git_dir.join("objects"), gix::hash::Kind::Sha1);
    let mut buf = vec![];
    let Ok(Some(object)) = store.try_find(&id, &mut buf) else { return Ok(false) };
    Ok(gix::objs::compute_hash(gix::hash::Kind::Sha1, object.kind, object.data).is_ok_and(|actual| actual == id))
}

/// A damaged object in the store that this write has no whole copy of: jj and gix skip writing an object the store
/// already names.
fn damaged_object(path: &Path) -> Error {
    Error::Engine {
        context: format!("placing object {}", object_hex(path)),
        message: "the store's copy fails its hash check and this write has no whole copy to replace it with; \
                  `fsck` lists what it damages"
            .into(),
    }
}

fn object_hex(path: &Path) -> String {
    path.iter().skip(1).map(|part| part.to_string_lossy()).collect()
}

/// The parent file a file of jj's metadata table names, if any. Reads only the header: a length, the parent's name
/// and the number of entries. An error when the file is missing or too short to hold one.
pub(crate) fn table_parent(table: &Path) -> std::io::Result<Option<String>> {
    table_header(File::open(table)?)
}

fn table_header(mut file: impl std::io::Read) -> std::io::Result<Option<String>> {
    let damaged = || std::io::Error::from(ErrorKind::InvalidData);
    let mut length = [0; 4];
    file.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    // A name is a hash in hex.
    if length > 1024 {
        return Err(damaged());
    }
    let mut name = vec![0; length];
    file.read_exact(&mut name)?;
    file.read_exact(&mut [0; 4])?;
    let name = String::from_utf8(name).map_err(|_| damaged())?;
    Ok(Some(name).filter(|n| !n.is_empty()))
}

/// Writes a file so that, after a crash or power cut, it holds either its old content or all of the new one.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let dir = path.parent().ok_or_else(|| Error::Refused(format!("{} has no directory", path.display())))?;
    let tmp = dir.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
    {
        let mut f = File::create(&tmp).map_err(Error::io(tmp.display()))?;
        f.write_all(bytes).map_err(Error::io(tmp.display()))?;
    }
    sync_file(&tmp)?;
    order(&tmp)?;
    kill_point("write_atomic.rename.before");
    std::fs::rename(&tmp, path).map_err(Error::io(path.display()))?;
    kill_point("write_atomic.renamed");
    sync_dir(dir)?;
    barrier(dir)
}

/// Flushes every file and directory under `root`. Issues no barrier.
pub(crate) fn sync_tree(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root).map_err(Error::io(root.display()))? {
        let entry = entry.map_err(Error::io(root.display()))?;
        let kind = entry.file_type().map_err(Error::io(entry.path().display()))?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            sync_file(&entry.path())?;
        }
    }
    sync_dir(root)
}

/// Flushes the entry of `path` in its directory, and of each directory above in its own: any of them may have been
/// made along with it, or by a process killed before it flushed them. Issues no barrier.
pub(crate) fn sync_parents(path: &Path) -> Result<()> {
    let path = std::path::absolute(path).map_err(Error::io(path.display()))?;
    for dir in path.ancestors().skip(1) {
        match sync_dir(dir) {
            // A directory the person cannot list is not one this process made.
            Err(Error::Io { source, .. }) if source.kind() == ErrorKind::PermissionDenied => {}
            done => done?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn durability(root: &Path) -> Durability {
        for dir in ["bridge/objects/pack", "repo/op_store/operations", "repo/op_store/views", "repo/store/extra/heads"]
        {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        Durability::new(root, &root.join("bridge"), Incoming::take(root).unwrap())
    }

    /// A refused write forgets exactly the keep refs listed since its mark, even when a placement in between took the
    /// list: forgetting by position would keep one listed after that placement, and the next write would place it.
    #[test]
    fn a_refused_write_forgets_the_refs_it_listed_even_after_a_placement_took_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let durability = durability(dir.path());
        durability.keep_ref("before");
        let mark = durability.refs_mark();
        durability.keep_ref("taken");
        durability.place_written().unwrap();
        durability.keep_ref("after");
        durability.forget_refs_since(mark);
        let written = lock(&durability.written);
        assert!(written.refs.is_empty() && written.listed.is_empty(), "{written:?}");
    }

    /// A flush that returned while another one still held files taken from the shared record would let its operation
    /// become visible before those files are durable.
    #[cfg(unix)]
    #[test]
    fn a_flush_waits_for_one_already_moving_recorded_files() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let durability = durability(dir.path());
        // Opening a pipe for reading waits for a writer, which holds the first flush inside its first file.
        durability.keep_ref("pipe");
        let pipe = durability.incoming.git_dir().join(KEEP_PREFIX).join("pipe");
        std::fs::create_dir_all(pipe.parent().unwrap()).unwrap();
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (done, finished) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| durability.flush());
            while !lock(&durability.written).refs.is_empty() {
                std::thread::yield_now();
            }
            scope.spawn(|| {
                let _ = durability.flush();
                done.send(()).unwrap();
            });
            let early = finished.recv_timeout(Duration::from_millis(300));
            let _writer = File::options().read(true).write(true).open(&pipe).unwrap();
            assert!(early.is_err(), "the second flush returned while the first was still flushing");
            finished.recv().unwrap();
        });
    }

    #[test]
    fn a_flush_that_failed_leaves_its_files_to_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let durability = durability(dir.path());
        let (object, keep) = (Path::new("objects/ab/cd"), Path::new(KEEP_PREFIX).join("c"));
        for file in [object, &keep] {
            let file = durability.incoming.git_dir().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x").unwrap();
        }
        durability.object("abcd");
        durability.keep_ref("c");
        // A file where the directory of the object has to be.
        let blocked = dir.path().join("bridge/objects/ab");
        std::fs::write(&blocked, "").unwrap();
        assert!(durability.flush().is_err());
        std::fs::remove_file(&blocked).unwrap();
        durability.flush().unwrap();
        for file in [object, &keep] {
            assert!(dir.path().join("bridge").join(file).is_file(), "{}", file.display());
        }
    }

    /// A loose object holding `bytes` written into `git_dir` as git would, and its path under it.
    fn loose_blob(git_dir: &Path, bytes: &[u8]) -> PathBuf {
        use gix::objs::Write as _;
        let store = gix::odb::loose::Store::at(git_dir.join("objects"), gix::hash::Kind::Sha1);
        let id = store.write_buf(gix::objs::Kind::Blob, bytes).unwrap();
        object_path(&id.to_string())
    }

    /// A name kept by a power cut without its content is replaced by the whole copy this write has, never trusted.
    #[test]
    fn an_object_in_the_store_that_fails_its_hash_check_is_replaced_by_the_whole_copy_written() {
        let dir = tempfile::tempdir().unwrap();
        let durability = durability(dir.path());
        let path = loose_blob(durability.incoming.git_dir(), b"x");
        let stored = dir.path().join("bridge").join(&path);
        let whole = std::fs::read(durability.incoming.git_dir().join(&path)).unwrap();
        std::fs::create_dir_all(stored.parent().unwrap()).unwrap();
        std::fs::write(&stored, b"").unwrap();
        let hex: String = path.iter().skip(1).map(|part| part.to_string_lossy()).collect();
        durability.object(&hex);
        durability.place_written().unwrap();
        assert_eq!(std::fs::read(&stored).unwrap(), whole);
    }

    /// With no whole copy to put in its place (jj skips writing an object the store names), the write is refused
    /// with the object named and `fsck` as the way on, and the damaged file is left for the check to report.
    #[test]
    fn an_object_in_the_store_that_fails_its_hash_check_with_no_whole_copy_refuses_and_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let durability = durability(dir.path());
        let blob = gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, b"x").unwrap().to_string();
        let path = object_path(&blob);
        let (incoming, stored) = (durability.incoming.git_dir().join(&path), dir.path().join("bridge").join(&path));
        for (file, bytes) in [(&incoming, &b"torn"[..]), (&stored, &b""[..])] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
        durability.object(&blob);
        let err = durability.place_written().unwrap_err().to_string();
        assert!(err.contains(&blob) && err.contains("fsck"), "{err}");
        assert_eq!(std::fs::read(&stored).unwrap(), b"");
    }

    #[test]
    fn what_is_written_again_and_again_is_listed_once() {
        let dir = tempfile::tempdir().unwrap();
        let durability = durability(dir.path());
        for _ in 0..3 {
            durability.object("abcd");
            durability.keep_ref("c");
        }
        let written = lock(&durability.written);
        assert_eq!((written.objects.len(), written.refs.len()), (1, 1));
    }

    /// The check runs each time a store is opened, so it must not read whole files.
    #[test]
    fn a_metadata_table_is_checked_by_its_header_alone() {
        struct Unreadable;
        impl std::io::Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("read past the header");
            }
        }
        use std::io::Read as _;
        let named = b"\x04\0\0\0abcd\x01\0\0\0";
        assert_eq!(table_header(named.chain(Unreadable)).unwrap().as_deref(), Some("abcd"));
        assert_eq!(table_header(b"\0\0\0\0\x01\0\0\0".chain(Unreadable)).unwrap(), None, "the first of its chain");
        assert!(table_header(&named[..8]).is_err(), "the number of entries is missing");
    }
}
