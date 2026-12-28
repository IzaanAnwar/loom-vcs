//! Sweeping what changed in a copy's private area before any operation or prune: loom's own unnamed builds are
//! recorded as abandoned, for a prune to save and free, and anything loom did not make, including whatever holds a
//! path the lane names in place of the named generation, is captured into a backup, recorded and reported. An entry of
//! the prune area that no record names is reported on every sweep and never touched. Every path is judged by identity,
//! never by its name alone.

use super::run::abandoned;
use super::{Backup, Why, lane_at, transact};
use crate::Result;
use crate::lanes::backend::{AreaItem, CopyBackend};
use crate::lanes::decide::area::{self, AreaEntry, Disposition, Naming};
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, TreeId};
use crate::lanes::lane::{Binding, Gen, Lane};

/// An entry of a copy's area loom did not make, or does not know, as a sweep found it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub binding: Binding,
    /// Where it was found.
    pub at: AreaEntry,
    /// The backup this sweep made of it; `None` when an earlier sweep made one, or, in the prune area, where entries
    /// are only reported.
    pub backup: Option<TreeId>,
}

/// Sweeps the entries of the copy's area that changed since the last sweep, and every prune-area entry no record
/// names. Each slot is one lookup in the store's slot index, so a sweep costs what changed, not what the area holds.
/// The caller holds the copy lock; the lane is read here, after it, so a publish recorded just before the lock was
/// taken still names its build.
pub(super) fn sweep(history: &mut dyn History, backend: &mut dyn CopyBackend, copy: CopyId) -> Result<Vec<Found>> {
    let lane = &lane_at(history, copy)?;
    let mut found = vec![];
    for item in backend.unsettled(&lane.place)? {
        let names = names_of(history, lane, &item)?;
        let named: Vec<&Binding> = names.retired.iter().chain(&names.pending).collect();
        match area::disposition(item.entry, naming(backend, &item, &named)?) {
            Disposition::Abandoned => {
                if let AreaEntry::Slot { generation, .. } = item.entry {
                    // A build a power cut could still undo is made durable before a record names it.
                    backend.fence(&lane.place)?;
                    let empty = history.trees_mut().empty_tree()?;
                    let build = Gen { id: generation, binding: item.binding.clone(), seen: empty };
                    let copy = lane.id;
                    transact::save(history, |c| c.lanes.put_retired(c.nodes, copy, &abandoned(&build)))?;
                }
            }
            Disposition::Foreign => {
                let backup = match history.head()?.lanes.is_foreign(history.nodes(), lane.id, &item.binding)? {
                    true => None,
                    false => record(history, backend, lane.id, &item.binding)?,
                };
                found.push(Found { binding: item.binding.clone(), at: item.entry, backup });
            }
            Disposition::Report => {
                found.push(Found { binding: item.binding.clone(), at: item.entry, backup: None });
                continue;
            }
            Disposition::Keep => {}
        }
        // A build the pending record names is judged again until that record resolves.
        if names.pending.is_empty() {
            backend.settle(&lane.place, &item)?;
        }
    }
    Ok(found)
}

/// The generations the lane names at an entry's path: the retired one whose slot it is, or every retired generation for
/// an entry of the prune area, whose names are fresh; and the pending publish's generations at its slot.
struct Names {
    retired: Vec<Binding>,
    pending: Vec<Binding>,
}

fn names_of(history: &dyn History, lane: &Lane, item: &AreaItem) -> Result<Names> {
    let mut names = Names { retired: vec![], pending: vec![] };
    let path = match item.entry {
        AreaEntry::Slot { generation, .. } => Some(generation),
        AreaEntry::Prune => None,
        AreaEntry::Own | AreaEntry::Unknown => return Ok(names),
    };
    if let AreaEntry::Slot { .. } = item.entry
        && let Some(pending) = &lane.pending
        && Some(pending.slot) == path
    {
        names.pending = pending.next.iter().chain(&pending.prior).map(|g| g.binding.clone()).collect();
    }
    let (head, nodes) = (history.head()?, history.nodes());
    names.retired = match path {
        Some(slot) => {
            head.lanes.retired_in_slot(nodes, lane.id, slot)?.into_iter().map(|r| r.generation.binding).collect()
        }
        None => head.lanes.retired(nodes, lane.id)?.into_iter().map(|r| r.generation.binding).collect(),
    };
    Ok(names)
}

fn naming(backend: &dyn CopyBackend, item: &AreaItem, named: &[&Binding]) -> Result<Naming> {
    if named.is_empty() {
        return Ok(Naming::Unnamed);
    }
    for generation in named {
        if backend.same_entry(&item.binding, generation)? {
            return Ok(Naming::Named);
        }
    }
    Ok(Naming::NamedOther)
}

/// Captures a foreign entry into a backup and records it, in one operation. Returns the backup, unless another
/// operation recorded the entry first.
pub(super) fn record(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    copy: CopyId,
    entry: &Binding,
) -> Result<Option<TreeId>> {
    let backup = backend.capture_entry(history.trees_mut(), entry)?;
    let (added, _) = transact::save(history, |c| {
        let added = c.lanes.add_foreign(c.nodes, copy, entry)?;
        if added {
            c.backups.push(Backup { tree: backup.clone(), why: Why::Foreign });
        }
        Ok(added)
    })?;
    Ok(added.then_some(backup))
}
