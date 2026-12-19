//! An operation log held in memory: the reference `History` for tests and scale runs.
//!
//! Each operation is a snapshot of the lanes and of every change's state. Trees and lane tries share one node store,
//! so the bytes a save costs can be measured.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;

use super::trees::{blob, root_of};
use crate::lanes::history::{Carry, ChangeTree, Edit, FileBytes, Head, History, Published, PublisherLock, Trees};
use crate::lanes::ids::{ChangeId, OpId, TreeId};
use crate::lanes::lane_store::LaneRoot;
use crate::lanes::trie::{self, MemoryNodes, NodeStore};
use crate::{Error, Result};

#[derive(Clone, Default)]
struct Snapshot {
    lanes: LaneRoot,
    changes: BTreeMap<ChangeId, ChangeTree>,
    backups: Vec<TreeId>,
}

#[derive(Default)]
pub struct MemoryHistory {
    nodes: MemoryNodes,
    ops: Vec<Snapshot>,
    publisher_locked: Rc<Cell<bool>>,
    /// Publishes still to lose to another writer, as if another process published first.
    interference: u32,
    /// Publishes that lost their compare since the last one that won.
    losing: u32,
    /// The most publishes that lost in a row.
    longest_losing: u32,
    /// Changes another writer moves, one just before each coming publish, as if it published first.
    races: Vec<(ChangeId, ChangeTree)>,
}

impl MemoryHistory {
    pub fn new() -> Self {
        Self { ops: vec![Snapshot::default()], ..Self::default() }
    }

    /// Another writer's operation that sets a change's tree.
    pub fn set_change(&mut self, change: &ChangeId, state: ChangeTree) {
        let mut next = self.latest().clone();
        next.changes.insert(change.clone(), state);
        self.ops.push(next);
    }

    /// Makes the next `publishes` publishes lose their compare, unless the publisher lock is held.
    pub fn interfere(&mut self, publishes: u32) {
        self.interference = publishes;
    }

    /// Another writer sets `change` to `state` just before the next publish that does not hold the publisher lock;
    /// each call queues one more.
    pub fn race(&mut self, change: &ChangeId, state: ChangeTree) {
        self.races.push((change.clone(), state));
    }

    /// The most publishes that lost their compare in a row before one won.
    pub fn longest_losing(&self) -> u32 {
        self.longest_losing
    }

    fn lose(&mut self) -> Published {
        self.losing += 1;
        self.longest_losing = self.longest_losing.max(self.losing);
        Published::Moved
    }

    /// Trees kept whole because no single commit could take them.
    pub fn backups(&self) -> &[TreeId] {
        &self.latest().backups
    }

    /// The node store, for building a large base tree in one pass and measuring what saves write.
    pub fn memory_nodes(&mut self) -> &mut MemoryNodes {
        &mut self.nodes
    }

    fn latest(&self) -> &Snapshot {
        self.ops.last().expect("the first operation always exists")
    }

    fn head_id(&self) -> OpId {
        OpId::new(&(self.ops.len() as u64 - 1).to_be_bytes()).expect("eight bytes")
    }

    fn apply(&mut self, mut next: Snapshot, carries: Vec<Carry>) -> Result<Snapshot> {
        for carry in carries {
            match next.changes.get(&carry.change).cloned() {
                Some(ChangeTree::One(head)) => {
                    let merged = merge(&mut self.nodes, &head, &carry.base, &carry.captured)?;
                    next.changes.insert(carry.change, ChangeTree::One(merged));
                }
                _ => next.backups.push(carry.captured),
            }
        }
        Ok(next)
    }
}

impl History for MemoryHistory {
    fn head(&self) -> Result<Head> {
        Ok(Head { op: self.head_id(), lanes: self.latest().lanes })
    }

    fn change_tree(&self, at: &Head, change: &ChangeId) -> Result<ChangeTree> {
        let index: [u8; 8] = at.op.as_bytes().try_into().map_err(|_| Error::NotFound(format!("{:?}", at.op)))?;
        let snapshot =
            self.ops.get(u64::from_be_bytes(index) as usize).ok_or(Error::NotFound(format!("{:?}", at.op)))?;
        Ok(snapshot.changes.get(change).cloned().unwrap_or(ChangeTree::Gone))
    }

    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published> {
        if self.interference > 0 && !self.publisher_locked.get() {
            self.interference -= 1;
            self.ops.push(self.latest().clone());
            return Ok(self.lose());
        }
        if !self.races.is_empty() && !self.publisher_locked.get() {
            let (change, state) = self.races.remove(0);
            self.set_change(&change, state);
        }
        if base.op != self.head_id() {
            return Ok(self.lose());
        }
        self.losing = 0;
        let mut next = Snapshot { lanes: edit.lanes, ..self.latest().clone() };
        next.backups.extend(edit.backups);
        let next = self.apply(next, edit.carries)?;
        self.ops.push(next);
        self.head().map(Published::Done)
    }

    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>> {
        if self.publisher_locked.replace(true) {
            return Err(Error::Unavailable("the publisher lock is held".into()));
        }
        Ok(Box::new(MemoryPublisherLock(self.publisher_locked.clone())))
    }

    fn trees(&self) -> &dyn Trees {
        &self.nodes
    }

    fn trees_mut(&mut self) -> &mut dyn Trees {
        &mut self.nodes
    }

    fn nodes(&self) -> &dyn NodeStore {
        &self.nodes
    }

    fn nodes_mut(&mut self) -> &mut dyn NodeStore {
        &mut self.nodes
    }
}

struct MemoryPublisherLock(Rc<Cell<bool>>);

impl PublisherLock for MemoryPublisherLock {}

impl Drop for MemoryPublisherLock {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// Applies `captured - base` onto `head`, path by path. Where both moved a path differently, both versions are kept in
/// one file, so nothing is lost.
fn merge(nodes: &mut MemoryNodes, head: &TreeId, base: &TreeId, captured: &TreeId) -> Result<TreeId> {
    let changes = trie::diff(nodes, root_of(base)?, root_of(captured)?)?;
    let file = |id: Option<Box<[u8]>>| id.map(|id| blob(nodes, &id)).transpose();
    let mut edits: Vec<(String, Option<FileBytes>)> = vec![];
    for (path, before, after) in changes {
        let path = String::from_utf8(path.into_vec()).map_err(|_| Error::Refused("a path is not UTF-8".into()))?;
        let (before, after) = (file(before)?, file(after)?);
        let ours = nodes.file(head, &path)?;
        if ours == before {
            edits.push((path, after));
        } else if ours != after {
            edits.push((path, Some(both(ours.as_deref(), after.as_deref()))));
        }
    }
    nodes.edit(head, &edits)
}

fn both(head: Option<&[u8]>, captured: Option<&[u8]>) -> FileBytes {
    let side = |bytes: Option<&[u8]>| bytes.map_or_else(|| b"(deleted)\n".to_vec(), <[u8]>::to_vec);
    [b"<<<<<<< change\n".to_vec(), side(head), b"=======\n".to_vec(), side(captured), b">>>>>>> copy\n".to_vec()]
        .concat()
        .into_boxed_slice()
}
