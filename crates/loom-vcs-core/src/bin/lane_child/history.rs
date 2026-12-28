//! A history that outlives its process, for crash tests: `MemoryHistory` with every call that changes it appended to a
//! journal, which each process that opens the journal replays. A publish is in the history once its entry is in the
//! journal; the entries before it hold the trees and lane nodes it names. Entries are appended under a lock, a publish
//! compared against the head there, so two processes publish one at a time; the publisher lock holds within one
//! process only. The journal survives a kill, not a power cut: crash tests that cut power use the store's own model.

use std::fs::{File as FsFile, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::sync::Arc;

use loom_vcs_core::lanes::history::{
    Carry, ChangeTree, Edit, File, FileKind, Head, History, Published, PublisherLock, Trees,
};
use loom_vcs_core::lanes::ids::{ChangeId, OpId, TreeId};
use loom_vcs_core::lanes::lane_store::LaneRoot;
use loom_vcs_core::lanes::memory::MemoryHistory;
use loom_vcs_core::lanes::trie::{NodeId, NodeStore};
use loom_vcs_core::{Error, Result};

pub struct DurableHistory {
    inner: MemoryHistory,
    journal: FsFile,
    /// How far into the journal `inner` has replayed.
    read: u64,
}

/// One call that changed the history.
enum Entry {
    Tree { base: TreeId, edits: Vec<(String, Option<File>)> },
    Node(Vec<u8>),
    Change { change: ChangeId, state: ChangeTree },
    Publish { base: OpId, edit: Box<Edit> },
}

impl DurableHistory {
    /// Opens the journal at `path`, making an empty history there if there is none.
    pub fn open(path: &Path) -> Result<Self> {
        let journal =
            OpenOptions::new().read(true).append(true).create(true).open(path).map_err(|e| io(path.display(), e))?;
        let mut history = Self { inner: MemoryHistory::new(), journal, read: 0 };
        history.locked(|_| Ok(()))?;
        Ok(history)
    }

    /// Another writer's operation that sets a change's tree.
    pub fn set_change(&mut self, change: &ChangeId, state: ChangeTree) -> Result<()> {
        self.locked(|history| {
            history.inner.set_change(change, state.clone());
            history.append(&Entry::Change { change: change.clone(), state })
        })
    }

    /// Runs `f` holding the journal's lock, with every entry another process appended replayed first.
    fn locked<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let fd = self.journal.as_raw_fd();
        // SAFETY: `fd` is the journal's open descriptor for the whole call.
        if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
            return Err(io("lock the journal", std::io::Error::last_os_error()));
        }
        let out = self.catch_up().and_then(|()| f(self));
        // SAFETY: as above; the lock is this descriptor's.
        unsafe { libc::flock(fd, libc::LOCK_UN) };
        out
    }

    /// Replays the entries past `read`. A torn last entry, as a kill in the middle of an append leaves, is cut off.
    fn catch_up(&mut self) -> Result<()> {
        let mut bytes = vec![];
        self.journal.seek(SeekFrom::Start(self.read)).map_err(|e| io("read the journal", e))?;
        self.journal.read_to_end(&mut bytes).map_err(|e| io("read the journal", e))?;
        let mut at = 0;
        while let Some((entry, len)) = next_entry(&bytes[at..])? {
            self.apply(entry)?;
            at += len;
        }
        self.read += at as u64;
        if at < bytes.len() {
            self.journal.set_len(self.read).map_err(|e| io("cut a torn journal entry", e))?;
        }
        Ok(())
    }

    fn apply(&mut self, entry: Entry) -> Result<()> {
        match entry {
            Entry::Tree { base, edits } => self.inner.trees_mut().edit(&base, &edits).map(drop),
            Entry::Node(bytes) => self.inner.nodes_mut().put(bytes).map(drop),
            Entry::Change { change, state } => {
                self.inner.set_change(&change, state);
                Ok(())
            }
            Entry::Publish { base, edit } => {
                let head = self.inner.head()?;
                if head.op != base {
                    return Err(corrupt());
                }
                self.inner.publish(&head, *edit).map(drop)
            }
        }
    }

    /// Appends the entry of a call that succeeded. Called under the lock, after `catch_up`.
    fn append(&mut self, entry: &Entry) -> Result<()> {
        let payload = encode(entry)?;
        let mut framed = (payload.len() as u32).to_be_bytes().to_vec();
        framed.extend(crc32fast::hash(&payload).to_be_bytes());
        framed.extend(payload);
        self.journal.write_all(&framed).map_err(|e| io("append to the journal", e))?;
        self.read += framed.len() as u64;
        Ok(())
    }
}

impl History for DurableHistory {
    fn head(&self) -> Result<Head> {
        self.inner.head()
    }

    fn change_tree(&self, at: &Head, change: &ChangeId) -> Result<ChangeTree> {
        self.inner.change_tree(at, change)
    }

    fn holds_backup(&self, tree: &TreeId) -> Result<bool> {
        self.inner.holds_backup(tree)
    }

    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published> {
        loom_vcs_core::fault::kill_point("history.publish");
        self.locked(|history| {
            if history.inner.head()?.op != base.op {
                return Ok(Published::Moved);
            }
            let published = history.inner.publish(base, edit.clone())?;
            history.append(&Entry::Publish { base: base.op.clone(), edit: Box::new(edit) })?;
            Ok(published)
        })
    }

    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>> {
        self.inner.lock_publisher()
    }

    fn trees(&self) -> &dyn Trees {
        self
    }

    fn trees_mut(&mut self) -> &mut dyn Trees {
        self
    }

    fn nodes(&self) -> &dyn NodeStore {
        self
    }

    fn nodes_mut(&mut self) -> &mut dyn NodeStore {
        self
    }
}

impl Trees for DurableHistory {
    fn empty_tree(&mut self) -> Result<TreeId> {
        self.inner.trees_mut().empty_tree()
    }

    fn file(&self, tree: &TreeId, path: &str) -> Result<Option<File>> {
        self.inner.trees().file(tree, path)
    }

    fn edit(&mut self, base: &TreeId, edits: &[(String, Option<File>)]) -> Result<TreeId> {
        self.locked(|history| {
            let tree = history.inner.trees_mut().edit(base, edits)?;
            history.append(&Entry::Tree { base: base.clone(), edits: edits.to_vec() })?;
            Ok(tree)
        })
    }

    fn diff(&self, from: &TreeId, to: &TreeId) -> Result<Vec<(String, Option<File>)>> {
        self.inner.trees().diff(from, to)
    }

    fn paths(&self, tree: &TreeId) -> Result<Vec<(String, FileKind)>> {
        self.inner.trees().paths(tree)
    }
}

impl NodeStore for DurableHistory {
    fn get(&self, id: &NodeId) -> Result<Arc<[u8]>> {
        self.inner.nodes().get(id)
    }

    fn put(&mut self, bytes: Vec<u8>) -> Result<NodeId> {
        self.locked(|history| {
            let id = history.inner.nodes_mut().put(bytes.clone())?;
            history.append(&Entry::Node(bytes))?;
            Ok(id)
        })
    }
}

/// The first whole entry in `bytes` and its framed length, or `None` at the end or at a torn entry.
fn next_entry(bytes: &[u8]) -> Result<Option<(Entry, usize)>> {
    let Some((len, rest)) = bytes.split_first_chunk::<4>() else { return Ok(None) };
    let Some((crc, rest)) = rest.split_first_chunk::<4>() else { return Ok(None) };
    let len = u32::from_be_bytes(*len) as usize;
    let Some(payload) = rest.get(..len) else { return Ok(None) };
    if crc32fast::hash(payload) != u32::from_be_bytes(*crc) {
        return Ok(None);
    }
    Ok(Some((decode(payload)?, 8 + len)))
}

const TREE: u8 = 1;
const NODE: u8 = 2;
const CHANGE: u8 = 3;
const PUBLISH: u8 = 4;

fn encode(entry: &Entry) -> Result<Vec<u8>> {
    let mut w = vec![];
    match entry {
        Entry::Tree { base, edits } => {
            w.push(TREE);
            put(&mut w, base.as_bytes());
            put_len(&mut w, edits.len());
            for (path, file) in edits {
                put(&mut w, path.as_bytes());
                put_file(&mut w, file.as_ref());
            }
        }
        Entry::Node(bytes) => {
            w.push(NODE);
            put(&mut w, bytes);
        }
        Entry::Change { change, state } => {
            w.push(CHANGE);
            put(&mut w, change.as_bytes());
            put_state(&mut w, state);
        }
        Entry::Publish { base, edit } => {
            w.push(PUBLISH);
            put(&mut w, base.as_bytes());
            put(&mut w, &edit.lanes.encode()?);
            put_len(&mut w, edit.carries.len());
            for carry in &edit.carries {
                put(&mut w, carry.change.as_bytes());
                put(&mut w, carry.base.as_bytes());
                put(&mut w, carry.captured.as_bytes());
            }
            put_len(&mut w, edit.backups.len());
            for backup in &edit.backups {
                put(&mut w, backup.as_bytes());
            }
        }
    }
    Ok(w)
}

fn decode(payload: &[u8]) -> Result<Entry> {
    let mut r = Reader(payload);
    let entry = match r.u8()? {
        TREE => {
            let base = TreeId::new(r.bytes()?)?;
            let edits = (0..r.len()?)
                .map(|_| Ok((String::from_utf8(r.bytes()?.to_vec()).map_err(|_| corrupt())?, r.file()?)))
                .collect::<Result<_>>()?;
            Entry::Tree { base, edits }
        }
        NODE => Entry::Node(r.bytes()?.to_vec()),
        CHANGE => Entry::Change { change: ChangeId::new(r.bytes()?)?, state: r.state()? },
        PUBLISH => {
            let base = OpId::new(r.bytes()?)?;
            let lanes = LaneRoot::decode(r.bytes()?)?;
            let carries = (0..r.len()?)
                .map(|_| {
                    let change = ChangeId::new(r.bytes()?)?;
                    Ok(Carry { change, base: TreeId::new(r.bytes()?)?, captured: TreeId::new(r.bytes()?)? })
                })
                .collect::<Result<_>>()?;
            let backups = (0..r.len()?).map(|_| TreeId::new(r.bytes()?)).collect::<Result<_>>()?;
            Entry::Publish { base, edit: Box::new(Edit { lanes, carries, backups }) }
        }
        _ => return Err(corrupt()),
    };
    if !r.0.is_empty() {
        return Err(corrupt());
    }
    Ok(entry)
}

fn io(context: impl std::fmt::Display, source: std::io::Error) -> Error {
    Error::Io { context: context.to_string(), source }
}

fn corrupt() -> Error {
    Error::Refused("a journal entry is corrupt".into())
}

fn put_len(w: &mut Vec<u8>, n: usize) {
    w.extend((n as u64).to_be_bytes());
}

fn put(w: &mut Vec<u8>, bytes: &[u8]) {
    put_len(w, bytes.len());
    w.extend(bytes);
}

fn put_file(w: &mut Vec<u8>, file: Option<&File>) {
    match file {
        None => w.push(0),
        Some(file) => {
            w.push(match file.kind {
                FileKind::Normal => 1,
                FileKind::Executable => 2,
                FileKind::Symlink => 3,
            });
            put(w, &file.bytes);
        }
    }
}

fn put_state(w: &mut Vec<u8>, state: &ChangeTree) {
    match state {
        ChangeTree::One(tree) => {
            w.push(1);
            put(w, tree.as_bytes());
        }
        ChangeTree::Divergent => w.push(2),
        ChangeTree::Gone => w.push(3),
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Result<u8> {
        let (first, rest) = self.0.split_first().ok_or_else(corrupt)?;
        self.0 = rest;
        Ok(*first)
    }

    fn len(&mut self) -> Result<usize> {
        let (n, rest) = self.0.split_first_chunk::<8>().ok_or_else(corrupt)?;
        self.0 = rest;
        usize::try_from(u64::from_be_bytes(*n)).map_err(|_| corrupt())
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.len()?;
        let (bytes, rest) = self.0.split_at_checked(n).ok_or_else(corrupt)?;
        self.0 = rest;
        Ok(bytes)
    }

    fn file(&mut self) -> Result<Option<File>> {
        let kind = match self.u8()? {
            0 => return Ok(None),
            1 => FileKind::Normal,
            2 => FileKind::Executable,
            3 => FileKind::Symlink,
            _ => return Err(corrupt()),
        };
        Ok(Some(File { kind, bytes: self.bytes()?.into() }))
    }

    fn state(&mut self) -> Result<ChangeTree> {
        match self.u8()? {
            1 => Ok(ChangeTree::One(TreeId::new(self.bytes()?)?)),
            2 => Ok(ChangeTree::Divergent),
            3 => Ok(ChangeTree::Gone),
            _ => Err(corrupt()),
        }
    }
}
