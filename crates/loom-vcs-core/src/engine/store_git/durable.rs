//! Making writes survive a power cut.
//!
//! The rule: a file found on disk proves nothing. Another process may have written it and been killed before it
//! flushed anything, so it can still be lost with the power. A process publishes an operation, archives a commit or
//! removes a second copy only on the strength of what it flushed itself, or of what an already published operation
//! names (its own publisher flushed that first). `Durability` is the one place this holds:
//!
//! - every file this process writes is recorded in `Pending`, even when it already existed;
//! - every pack is flushed once by each process that relies on the store, whoever wrote it, because any object a
//!   write finds already stored may sit in it;
//! - history that this process did not write (an import, commits being archived) is adopted first
//!   (`GitStore::adopt`), which records the loose objects it reaches;
//! - a loose object is removed only for a pack this process flushed.
//!
//! jj and gix write objects, operation files and metadata without flushing directory entries, and gix does not
//! flush object contents at all, so directories are recorded and flushed along with files.
//!
//! On Apple storage `fsync` only hands data to the drive, which may still lose it; `F_FULLFSYNC` empties the drive's
//! cache for the whole device. So each file and directory gets a plain `fsync`, and one barrier (`F_FULLFSYNC`)
//! then makes all of them durable at once. On Linux `fsync` already reaches stable storage and the barrier is free.

use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::op_heads::Flush;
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

/// Flushes one file's contents, unless it is gone: files in the store are only ever removed once something durable
/// holds the same content (a pack for a loose object, the archive chain for a keep ref).
fn sync_file_if_present(path: &Path) -> Result<()> {
    match sync_file(path) {
        Err(Error::Io { source, .. }) if source.kind() == ErrorKind::NotFound => Ok(()),
        done => done,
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

/// Makes everything flushed so far durable.
pub(crate) fn barrier(any_path_on_volume: &Path) -> Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd as _;
        let file = File::open(any_path_on_volume).map_err(Error::io(any_path_on_volume.display()))?;
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_FULLFSYNC) } != 0 {
            return Err(Error::io(any_path_on_volume.display())(std::io::Error::last_os_error()));
        }
    }
    journal_flush(Flushed::Barrier, any_path_on_volume);
    Ok(())
}

/// Paths written since the last flush. Shared by everything in the store that writes on a transaction's behalf.
#[derive(Debug, Default)]
pub(crate) struct Pending {
    inner: Mutex<PendingSet>,
}

#[derive(Debug, Default)]
struct PendingSet {
    files: BTreeSet<PathBuf>,
    dirs: BTreeSet<PathBuf>,
}

impl Pending {
    /// Records a file that was created or rewritten; its directory is flushed too.
    pub(crate) fn file(&self, path: PathBuf) {
        let mut set = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(dir) = path.parent() {
            set.dirs.insert(dir.to_path_buf());
        }
        set.files.insert(path);
    }

    /// Records a loose object of `git_dir`. Its two-letter directory may be as new as the object, whoever made it, so
    /// `objects/` is flushed as well. An object that is already packed has no loose file; the flush skips it.
    pub(crate) fn object(&self, git_dir: &Path, hex: &str) {
        let objects = git_dir.join("objects");
        self.file_in_tree(objects.join(&hex[..2]).join(&hex[2..]), &objects);
    }

    /// Records a file that may sit in directories created along with it: its directory and every directory up to
    /// and including `top` are flushed too, so a new directory's own entry in its parent is never lost.
    pub(crate) fn file_in_tree(&self, path: PathBuf, top: &Path) {
        let mut set = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut dir = path.parent();
        while let Some(d) = dir {
            set.dirs.insert(d.to_path_buf());
            if d == top || !d.starts_with(top) {
                break;
            }
            dir = d.parent();
        }
        set.files.insert(path);
    }

    /// Flushes every recorded file, then every recorded directory, and leaves them unrecorded; on an error they stay
    /// recorded. Issues no barrier.
    fn flush(&self) -> Result<()> {
        let set = std::mem::take(&mut *self.inner.lock().unwrap_or_else(|e| e.into_inner()));
        let done = set.files.iter().try_for_each(|file| sync_file_if_present(file));
        let done = done.and_then(|()| set.dirs.iter().try_for_each(|dir| sync_dir(dir)));
        if done.is_err() {
            self.restore(set);
        }
        done
    }

    fn restore(&self, set: PendingSet) {
        let mut now = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        now.files.extend(set.files);
        now.dirs.extend(set.dirs);
    }
}

/// The gate in front of everything that relies on the store's files: see the rule at the top of this module.
#[derive(Debug)]
pub(crate) struct Durability {
    root: PathBuf,
    git_dir: PathBuf,
    /// jj's table of commit metadata.
    extras: PathBuf,
    pending: Arc<Pending>,
    /// Packs and metadata tables this process made durable, by path: each is named by its content and never
    /// rewritten. Held for a whole flush, so a flush never returns while another is still flushing files it took
    /// from `pending`.
    durable: Mutex<HashSet<PathBuf>>,
}

impl Durability {
    pub(crate) fn new(root: &Path, git_dir: &Path, extras: PathBuf, pending: Arc<Pending>) -> Self {
        Self {
            root: root.to_path_buf(),
            git_dir: git_dir.to_path_buf(),
            extras,
            pending,
            durable: Mutex::new(HashSet::new()),
        }
    }

    /// Flushes the packs this process has not made durable yet.
    fn flush_packs(&self, durable: &HashSet<PathBuf>, flushed: &mut Vec<PathBuf>) -> Result<()> {
        let dir = self.git_dir.join("objects/pack");
        let Ok(entries) = std::fs::read_dir(&dir) else { return Ok(()) };
        let before = flushed.len();
        for path in entries.filter_map(|e| e.ok()).map(|e| e.path()) {
            // git builds packs under temporary names and renames them.
            let is_pack = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("pack-"));
            if is_pack && !durable.contains(&path) {
                sync_file_if_present(&path)?;
                flushed.push(path);
            }
        }
        if flushed.len() > before {
            sync_dir(&dir)?;
            sync_dir(&self.git_dir.join("objects"))?;
        }
        Ok(())
    }

    /// Flushes jj's metadata table: each head marker and the chain of table files under it. A marker whose chain
    /// lost a file makes every commit unreadable.
    fn flush_extras(&self, durable: &HashSet<PathBuf>, flushed: &mut Vec<PathBuf>) -> Result<()> {
        let heads = self.extras.join("heads");
        let Ok(entries) = std::fs::read_dir(&heads) else { return Ok(()) };
        for head in entries.filter_map(|e| e.ok()) {
            let mut next = Some(self.extras.join(head.file_name()));
            while let Some(table) = next.take_if(|t| !durable.contains(t) && !flushed.contains(t)) {
                // A damaged chain is set aside when the store is next opened.
                let Ok(parent) = table_parent(&table) else { break };
                sync_file(&table)?;
                flushed.push(table);
                next = parent.map(|name| self.extras.join(name));
            }
        }
        sync_dir(&self.extras)?;
        sync_dir(&heads)
    }

    /// Removes loose objects that a pack made durable by this process also holds. A pack another process is still
    /// installing does not count, however complete it looks.
    pub(crate) fn prune_packed(&self) -> Result<()> {
        let durable = self.durable.lock().unwrap_or_else(|e| e.into_inner());
        let mut indexes = vec![];
        for index in durable.iter().filter(|p| p.extension().is_some_and(|e| e == "idx")) {
            if durable.contains(&index.with_extension("pack")) {
                let opened = gix::odb::pack::index::File::at(index, gix::hash::Kind::Sha1);
                indexes.push(opened.map_err(|e| Error::Engine {
                    context: format!("reading {}", index.display()),
                    message: e.to_string(),
                })?);
            }
        }
        for (id, path) in loose_objects(&self.git_dir) {
            if indexes.iter().any(|index| index.lookup(id).is_some()) {
                match std::fs::remove_file(&path) {
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(Error::io(path.display())(e)),
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

impl Flush for Durability {
    fn flush(&self) -> Result<()> {
        let mut durable = self.durable.lock().unwrap_or_else(|e| e.into_inner());
        let mut flushed = vec![];
        self.pending.flush()?;
        self.flush_packs(&durable, &mut flushed)?;
        self.flush_extras(&durable, &mut flushed)?;
        barrier(&self.root)?;
        durable.extend(flushed);
        Ok(())
    }
}

/// The loose objects of `git_dir`, each with its file.
pub(crate) fn loose_objects(git_dir: &Path) -> Vec<(gix::ObjectId, PathBuf)> {
    let list = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| e.ok());
    let mut out = vec![];
    for fanout in list(&git_dir.join("objects")) {
        let prefix = fanout.file_name();
        let Some(prefix) = prefix.to_str().filter(|p| p.len() == 2) else { continue };
        for object in list(&fanout.path()) {
            let hex = format!("{prefix}{}", object.file_name().to_string_lossy());
            if let Ok(id) = gix::ObjectId::from_hex(hex.as_bytes()) {
                out.push((id, object.path()));
            }
        }
    }
    out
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
    kill_point("write_atomic.rename.before");
    std::fs::rename(&tmp, path).map_err(Error::io(path.display()))?;
    // The data flushed above now lives under its final name.
    journal_flush(Flushed::File, path);
    sync_dir(dir)?;
    barrier(dir)
}

/// Flushes a git ref of `git_dir` (its loose file, or `packed-refs` once packed) and every directory from the ref's
/// own up to `git_dir`, so a ref whose directories were created with it survives a power cut. Issues no barrier.
pub(crate) fn sync_ref(git_dir: &Path, name: &str) -> Result<()> {
    let loose = git_dir.join(name);
    if loose.is_file() {
        sync_file(&loose)?;
    } else if git_dir.join("packed-refs").is_file() {
        sync_file(&git_dir.join("packed-refs"))?;
    }
    loose.ancestors().skip(1).take_while(|dir| dir.starts_with(git_dir)).try_for_each(sync_dir)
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

    fn durability(root: &Path) -> (Arc<Pending>, Durability) {
        let pending = Arc::new(Pending::default());
        let git_dir = root.join("bridge");
        std::fs::create_dir_all(git_dir.join("objects/pack")).unwrap();
        (pending.clone(), Durability::new(root, &git_dir, root.join("extra"), pending))
    }

    /// A flush that returned while another one still held files taken from the shared record would let its operation
    /// become visible before those files are durable.
    #[cfg(unix)]
    #[test]
    fn a_flush_waits_for_one_already_flushing_recorded_files() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let (pending, durability) = durability(dir.path());
        // Opening a pipe for reading waits for a writer, which holds the first flush inside its first file.
        let pipe = dir.path().join("pipe");
        let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        pending.file(pipe.clone());
        let (done, finished) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| durability.flush());
            while !pending.inner.lock().unwrap().files.is_empty() {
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
    fn a_directory_that_is_gone_is_flushed_in_the_one_above_it() {
        let dir = tempfile::tempdir().unwrap();
        let (pending, durability) = durability(dir.path());
        pending.file(dir.path().join("bridge/refs/jj/keep/1234"));
        durability.flush().unwrap();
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
