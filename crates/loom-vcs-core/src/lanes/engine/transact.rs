//! Saving lane changes as one operation each: compare and swap on the history's head, rebuilt from the new head when
//! another writer published first. After three lost compares the publisher lock is taken, so a busy store cannot
//! starve a save.

use super::{Backup, Why};
use crate::lanes::decide::publish::LOST_BEFORE_LOCK;
use crate::lanes::history::{Carry, ChangeTree, Edit, Head, History, Published};
use crate::lanes::ids::{ChangeId, CopyId, TreeId};
use crate::lanes::lane::Lane;
use crate::lanes::lane_store::LaneRoot;
use crate::lanes::trie::NodeStore;
use crate::{Error, Result};

/// What one save changes, built from the head it applies to.
pub(super) struct Change<'a> {
    pub lanes: &'a mut LaneRoot,
    pub nodes: &'a mut dyn NodeStore,
    pub carries: Vec<Carry>,
    pub backups: Vec<Backup>,
    /// The followed change and what it resolves to at the head this change applies to.
    followed: Option<(ChangeId, ChangeTree)>,
}

/// What became of a capture saved against the followed change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Saved {
    /// Merged into the change's one commit.
    Carried,
    /// The change is gone, so the capture is kept whole in a backup.
    BackedUp,
    /// The change is divergent: the capture is kept whole in a backup, and its base stays at the last tree that was
    /// not divergent, so the edits are carried once a person picks a commit (3.2). Until then the generation is kept.
    Frozen,
}

impl Saved {
    /// Whether the capture's tree becomes the base of the next capture.
    pub fn advances_base(self) -> bool {
        self != Saved::Frozen
    }
}

impl Change<'_> {
    pub fn lane(&self, copy: CopyId) -> Result<Lane> {
        self.lanes.lane(self.nodes, copy)?.ok_or_else(|| Error::NotFound(format!("copy {copy}")))
    }

    pub fn put(&mut self, lane: &Lane) -> Result<()> {
        self.lanes.put_lane(self.nodes, lane)
    }

    /// What the followed change resolves to at this change's head.
    pub fn followed(&self) -> Result<&ChangeTree> {
        self.followed.as_ref().map(|(_, tree)| tree).ok_or_else(|| Error::Refused("no change is followed".into()))
    }

    /// Saves a capture of the followed change, by what the change resolves to at this change's head: never against an
    /// earlier look, which another writer may have made stale. With no change followed, as for a build never
    /// published, the capture goes to a backup.
    pub fn keep(&mut self, base: &TreeId, captured: &TreeId) -> Result<Saved> {
        let (kept, into) = match &self.followed {
            None => (Saved::BackedUp, Err(Why::NeverPublished)),
            Some((change, ChangeTree::One(_))) => (Saved::Carried, Ok(change)),
            Some((_, ChangeTree::Gone)) => (Saved::BackedUp, Err(Why::ChangeGone)),
            Some((_, ChangeTree::Divergent)) => (Saved::Frozen, Err(Why::ChangeDivergent)),
        };
        if base != captured {
            match into {
                Ok(change) => {
                    let (change, base, captured) = (change.clone(), base.clone(), captured.clone());
                    self.carries.push(Carry { change, base, captured });
                }
                Err(why) => self.backups.push(Backup { tree: captured.clone(), why }),
            }
        }
        Ok(kept)
    }
}

/// Runs `edit` on the head and publishes the result, again on the new head each time another writer won. `edit` must
/// depend only on the head it is given, since it may run more than once. An edit that changes nothing publishes
/// nothing.
pub(super) fn save<T>(history: &mut dyn History, edit: impl FnMut(&mut Change) -> Result<T>) -> Result<(T, Head)> {
    save_following(history, None, edit)
}

/// `save`, with `change` resolved at each head the edit runs on, for edits that carry captures into it.
pub(super) fn save_following<T>(
    history: &mut dyn History,
    change: Option<&ChangeId>,
    edit: impl FnMut(&mut Change) -> Result<T>,
) -> Result<(T, Head)> {
    save_keeping(history, change, edit).map(|(value, head, _)| (value, head))
}

/// `save_following`, also returning the backups the operation kept. A capture made while the change is divergent is
/// kept only if the history holds no backup of that tree yet: its base stays where it was, so each operation until a
/// person picks a commit captures it again, and only a new edit is worth a new backup.
pub(super) fn save_keeping<T>(
    history: &mut dyn History,
    change: Option<&ChangeId>,
    mut edit: impl FnMut(&mut Change) -> Result<T>,
) -> Result<(T, Head, Vec<Backup>)> {
    let mut lost = 0;
    let mut lock = None;
    loop {
        let head = history.head()?;
        let followed = match change {
            Some(change) => Some((change.clone(), history.change_tree(&head, change)?)),
            None => None,
        };
        let mut lanes = head.lanes;
        let nodes = history.nodes_mut();
        let mut change = Change { lanes: &mut lanes, nodes, carries: vec![], backups: vec![], followed };
        let value = edit(&mut change)?;
        let Change { carries, backups, .. } = change;
        let backups = new_backups(history, backups)?;
        if lanes == head.lanes && carries.is_empty() && backups.is_empty() {
            return Ok((value, head, backups));
        }
        let trees = backups.iter().map(|backup| backup.tree.clone()).collect();
        match history.publish(&head, Edit { lanes, carries, backups: trees })? {
            Published::Done(head) => return Ok((value, *head, backups)),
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

/// The backups worth keeping: all but a divergent capture whose tree a backup already holds.
fn new_backups(history: &dyn History, backups: Vec<Backup>) -> Result<Vec<Backup>> {
    let mut kept: Vec<Backup> = vec![];
    for backup in backups {
        let repeat = backup.why == Why::ChangeDivergent
            && (kept.iter().any(|k| k.tree == backup.tree) || history.holds_backup(&backup.tree)?);
        if !repeat {
            kept.push(backup);
        }
    }
    Ok(kept)
}
