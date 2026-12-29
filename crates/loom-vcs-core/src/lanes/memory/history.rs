//! An operation log held in memory: the reference `History` for tests and scale runs.
//!
//! An operation records the lanes, every change's state and the backups kept, each as a root or a count, so a publish
//! costs what it changes, not how many changes or operations the log holds. Trees, lane tries and change states share
//! one node store, so what an operation costs can be measured.

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use super::changes;
use super::trees::{Costs, MemoryTrees, changes};
use crate::lanes::history::{Carry, ChangeTree, Edit, File, Head, History, Published, PublisherLock, Trees};
use crate::lanes::ids::{ChangeId, OpId, TreeId};
use crate::lanes::lane_store::LaneRoot;
use crate::lanes::trie::{NodeStore, Root};
use crate::{Error, Result};

/// One operation. It is `Copy` because recording an operation must not copy anything that grows with the log.
#[derive(Clone, Copy, Default)]
struct Snapshot {
    lanes: LaneRoot,
    changes: Root,
    /// How many of the log's backups had been kept by this operation.
    backups: usize,
}

#[derive(Default)]
pub struct MemoryHistory {
    trees: MemoryTrees,
    ops: Vec<Snapshot>,
    /// Every backup kept, oldest first. Operations only append, so each one's backups are a prefix.
    backups: Vec<TreeId>,
    publisher_locked: Rc<Cell<bool>>,
    /// Publishes still to lose to another writer, as if another process published first.
    interference: u32,
    /// Publishes that lost their compare since the last one that won.
    losing: u32,
    /// The most publishes that lost in a row.
    longest_losing: u32,
    /// Changes another writer moves, one just before each coming publish, as if it published first.
    races: Vec<(ChangeId, ChangeTree)>,
    /// A change another writer moves to a new tree before every publish that does not hold the publisher lock, and how
    /// many more times it does.
    moving: Option<(ChangeId, u32)>,
}

impl MemoryHistory {
    pub fn new() -> Self {
        Self { ops: vec![Snapshot::default()], ..Self::default() }
    }

    /// Another writer's operation that sets a change's tree.
    pub fn set_change(&mut self, change: &ChangeId, state: ChangeTree) {
        let mut next = *self.latest();
        next.changes = changes::set(&mut self.trees, next.changes, change, &state)
            .expect("a change id and a tree id each fit in one trie field");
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

    /// Another writer moves `change` to a new tree just before each coming publish that does not hold the publisher
    /// lock, at most `moves` more times, as on a busy change.
    pub fn keep_moving(&mut self, change: &ChangeId, moves: u32) {
        self.moving = Some((change.clone(), moves));
    }

    fn move_on(&mut self) -> Result<()> {
        let Some((change, left)) = self.moving.take() else { return Ok(()) };
        if left == 0 {
            return Ok(());
        }
        let head = self.head()?;
        if let ChangeTree::One(tree) = self.change_tree(&head, &change)? {
            let edit = [("moving".to_string(), Some(File::normal(left.to_be_bytes().to_vec())))];
            let moved = self.trees.edit(&tree, &edit)?;
            self.set_change(&change, ChangeTree::One(moved));
        }
        self.moving = Some((change, left - 1));
        Ok(())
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
        &self.backups[..self.latest().backups]
    }

    /// What the node store and trees have done so far, to bound what an operation costs.
    pub fn costs(&self) -> Costs {
        self.trees.costs()
    }

    fn latest(&self) -> &Snapshot {
        self.ops.last().expect("the first operation always exists")
    }

    fn head_id(&self) -> OpId {
        OpId::new(&(self.ops.len() as u64 - 1).to_be_bytes()).expect("eight bytes")
    }

    /// Applies each carry to its change, or keeps the capture as a backup when the change has no single commit. A store
    /// refuses a carry into an immutable change, so the engine backs such captures up itself.
    fn apply(&mut self, mut changes: Root, carries: Vec<Carry>) -> Result<Root> {
        for carry in carries {
            match changes::get(&self.trees, changes, &carry.change)? {
                ChangeTree::One(head) => {
                    let merged = merge(&mut self.trees, &head, &carry.base, &carry.captured)?;
                    changes = changes::set(&mut self.trees, changes, &carry.change, &ChangeTree::One(merged))?;
                }
                ChangeTree::Divergent | ChangeTree::Gone => self.backups.push(carry.captured),
                ChangeTree::Immutable(_) => {
                    return Err(Error::Immutable(format!("{:?} is not ours to rewrite", carry.change)));
                }
            }
        }
        Ok(changes)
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
        changes::get(&self.trees, snapshot.changes, change)
    }

    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published> {
        if self.interference > 0 && !self.publisher_locked.get() {
            self.interference -= 1;
            self.ops.push(*self.latest());
            return Ok(self.lose());
        }
        if !self.publisher_locked.get() {
            self.move_on()?;
        }
        if !self.races.is_empty() && !self.publisher_locked.get() {
            let (change, state) = self.races.remove(0);
            self.set_change(&change, state);
        }
        if base.op != self.head_id() {
            return Ok(self.lose());
        }
        self.losing = 0;
        let latest = *self.latest();
        // A publish that failed part way may have kept backups its operation never recorded.
        self.backups.truncate(latest.backups);
        self.backups.extend(edit.backups);
        let changes = self.apply(latest.changes, edit.carries)?;
        self.ops.push(Snapshot { lanes: edit.lanes, changes, backups: self.backups.len() });
        self.head().map(|head| Published::Done(Box::new(head)))
    }

    /// Memory keeps every node it was given: nothing to sweep.
    fn sweep_if_due(&mut self) -> Result<()> {
        Ok(())
    }

    /// One process holds a memory history, so nothing here waits.
    fn bound_waits(&mut self, _until: Option<Instant>) {}

    /// A scan of every backup: the reference history keeps them in a list, where a real one would index them.
    fn holds_backup(&self, tree: &TreeId) -> Result<bool> {
        Ok(self.backups().contains(tree))
    }

    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>> {
        if self.publisher_locked.replace(true) {
            return Err(Error::Unavailable("the publisher lock is held".into()));
        }
        Ok(Box::new(MemoryPublisherLock(self.publisher_locked.clone())))
    }

    fn trees(&self) -> &dyn Trees {
        &self.trees
    }

    fn trees_mut(&mut self) -> &mut dyn Trees {
        &mut self.trees
    }

    fn nodes(&self) -> &dyn NodeStore {
        &self.trees
    }

    fn nodes_mut(&mut self) -> &mut dyn NodeStore {
        &mut self.trees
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
fn merge(trees: &mut MemoryTrees, head: &TreeId, base: &TreeId, captured: &TreeId) -> Result<TreeId> {
    let mut edits: Vec<(String, Option<File>)> = vec![];
    for (path, before, after) in changes(trees, base, captured)? {
        let ours = trees.file(head, &path)?;
        if ours == before {
            edits.push((path, after));
        } else if ours != after {
            edits.push((path, Some(both(ours.as_ref(), after.as_ref()))));
        }
    }
    trees.edit(head, &edits)
}

fn both(head: Option<&File>, captured: Option<&File>) -> File {
    let side = |file: Option<&File>| file.map_or_else(|| b"(deleted)\n".to_vec(), |f| f.bytes.to_vec());
    File::normal(
        [b"<<<<<<< change\n".to_vec(), side(head), b"=======\n".to_vec(), side(captured), b">>>>>>> copy\n".to_vec()]
            .concat(),
    )
}
