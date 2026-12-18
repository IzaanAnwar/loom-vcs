//! Saving lane changes as one operation each: compare and swap on the history's head, rebuilt from the new head when
//! another writer published first. After three lost compares the publisher lock is taken, so a busy store cannot
//! starve a save.

use crate::lanes::history::{Carry, Edit, Head, History, Published};
use crate::lanes::ids::{ChangeId, CopyId, TreeId};
use crate::lanes::lane::Lane;
use crate::lanes::lane_store::LaneRoot;
use crate::lanes::trie::NodeStore;
use crate::{Error, Result};

/// Lost compares before the publisher lock is taken.
const LOST_BEFORE_LOCK: u32 = 3;

/// What one save changes, built from the head it applies to.
pub(super) struct Change<'a> {
    pub lanes: &'a mut LaneRoot,
    pub nodes: &'a mut dyn NodeStore,
    pub carries: Vec<Carry>,
    pub backups: Vec<TreeId>,
}

impl Change<'_> {
    pub fn lane(&self, copy: CopyId) -> Result<Lane> {
        self.lanes.lane(self.nodes, copy)?.ok_or_else(|| Error::NotFound(format!("copy {copy}")))
    }

    pub fn put(&mut self, lane: &Lane) -> Result<()> {
        self.lanes.put_lane(self.nodes, lane)
    }

    pub fn carry(&mut self, change: &ChangeId, base: &TreeId, captured: &TreeId) {
        if base != captured {
            self.carries.push(Carry { change: change.clone(), base: base.clone(), captured: captured.clone() });
        }
    }
}

/// Runs `edit` on the head and publishes the result, again on the new head each time another writer won. `edit` must
/// depend only on the head it is given, since it may run more than once.
pub(super) fn save<T>(history: &mut dyn History, mut edit: impl FnMut(&mut Change) -> Result<T>) -> Result<(T, Head)> {
    let mut lost = 0;
    let mut lock = None;
    loop {
        let head = history.head()?;
        let mut lanes = head.lanes;
        let mut change = Change { lanes: &mut lanes, nodes: history.nodes_mut(), carries: vec![], backups: vec![] };
        let value = edit(&mut change)?;
        let Change { carries, backups, .. } = change;
        match history.publish(&head, Edit { lanes, carries, backups })? {
            Published::Done(head) => return Ok((value, head)),
            Published::Moved if lock.is_some() => {
                return Err(Error::Unavailable("the head moved while the publisher lock was held".into()));
            }
            Published::Moved => {
                lost += 1;
                if lost == LOST_BEFORE_LOCK {
                    lock = Some(history.lock_publisher()?);
                }
            }
        }
    }
}
