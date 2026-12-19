//! Sweeping a copy's private area before any operation or reclaim: loom's own unnamed builds are removed, and anything
//! loom did not make, including whatever holds a path the lane names in place of the named generation, is captured
//! into a backup, recorded and reported. Every path is judged by identity, never by its name alone.

use super::transact;
use crate::Result;
use crate::lanes::backend::{AreaItem, CopyBackend};
use crate::lanes::decide::area::{self, AreaEntry, Disposition, Naming};
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, GenId};
use crate::lanes::lane::{Binding, Lane};

/// Sweeps the area of `lane` and returns the foreign entries found, recorded or not before.
pub(super) fn sweep(history: &mut dyn History, backend: &mut dyn CopyBackend, lane: &Lane) -> Result<Vec<Binding>> {
    let copy = lane.id;
    let head = history.head()?;
    let retired = head.lanes.retired(history.nodes(), copy)?;
    let recorded = head.lanes.foreign(history.nodes(), copy)?;
    let mut at_slot: Vec<(GenId, Binding)> = retired.iter().map(|r| (r.slot, r.generation.binding.clone())).collect();
    if let Some(pending) = &lane.pending
        && let Some(slotted) = pending.slotted()
    {
        let named = pending.next.iter().chain(&pending.prior);
        at_slot.extend(named.map(|g| (slotted.id, g.binding.clone())));
    }
    let at_reclaim: Vec<(GenId, Binding)> =
        retired.iter().map(|r| (r.generation.id, r.generation.binding.clone())).collect();
    let mut foreign = vec![];
    for item in backend.area(&lane.place)? {
        let named = match item.entry {
            AreaEntry::Slot { generation, .. } => names_at(&at_slot, generation),
            AreaEntry::Reclaim(generation) => names_at(&at_reclaim, generation),
            AreaEntry::Own | AreaEntry::Unknown => vec![],
        };
        match area::disposition(item.entry, naming(backend, &item, &named)?) {
            Disposition::RemoveBuild => {
                if let AreaEntry::Slot { generation, .. } = item.entry {
                    backend.remove_build(&lane.place, generation, &item.binding)?;
                }
            }
            Disposition::Foreign => {
                if !recorded.contains(&item.binding) {
                    record(history, backend, copy, &item.binding)?;
                }
                foreign.push(item.binding);
            }
            Disposition::Keep => {}
        }
    }
    Ok(foreign)
}

fn names_at(named: &[(GenId, Binding)], path: GenId) -> Vec<&Binding> {
    named.iter().filter(|(at, _)| *at == path).map(|(_, binding)| binding).collect()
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

/// Captures a foreign entry into a backup and records it, in one operation.
fn record(history: &mut dyn History, backend: &mut dyn CopyBackend, copy: CopyId, entry: &Binding) -> Result<()> {
    let backup = backend.capture_entry(history.trees_mut(), entry)?;
    transact::save(history, |c| {
        c.lanes.add_foreign(c.nodes, copy, entry)?;
        c.backups.push(backup.clone());
        Ok(())
    })?;
    Ok(())
}
