//! Sweeping what changed in a copy's private area before any operation or prune: loom's own unnamed builds are
//! removed, and anything loom did not make, including whatever holds a path the lane names in place of the named
//! generation, is captured into a backup, recorded and reported. An entry of the prune area that no record names is
//! reported on every sweep and never touched. Every path is judged by identity, never by its name alone.

use super::transact;
use crate::Result;
use crate::lanes::backend::{AreaItem, CopyBackend};
use crate::lanes::decide::area::{self, AreaEntry, Disposition, Naming};
use crate::lanes::history::History;
use crate::lanes::ids::CopyId;
use crate::lanes::lane::{Binding, Lane};

/// What a sweep found that loom did not make.
#[derive(Default)]
pub(super) struct Found {
    /// Kept, captured into backups and recorded.
    pub foreign: Vec<Binding>,
    /// In the prune area, named by no record: only reported.
    pub stranded: Vec<Binding>,
}

/// Sweeps the entries of the area of `lane` that changed since the last sweep, and every prune-area entry no record
/// names. Each entry is looked up by the number it records, so a sweep costs what changed, not what the area holds.
pub(super) fn sweep(history: &mut dyn History, backend: &mut dyn CopyBackend, lane: &Lane) -> Result<Found> {
    let mut found = Found::default();
    for item in backend.unsettled(&lane.place)? {
        let names = names_of(history, backend, lane, &item)?;
        let named: Vec<&Binding> = names.retired.iter().chain(&names.pending).collect();
        match area::disposition(item.entry, naming(backend, &item, &named)?) {
            Disposition::RemoveBuild => {
                if let AreaEntry::Slot { generation, .. } = item.entry {
                    backend.remove_build(&lane.place, generation, &item.binding)?;
                }
                continue;
            }
            Disposition::Foreign => {
                let head = history.head()?;
                if !head.lanes.foreign(history.nodes(), lane.id)?.contains(&item.binding) {
                    record(history, backend, lane.id, &item.binding)?;
                }
                found.foreign.push(item.binding.clone());
            }
            Disposition::Report => {
                found.stranded.push(item.binding.clone());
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

/// The generations the lane names at an entry's path: the retired one the entry records it was built as, when that one
/// is at this path, and the pending publish's generations at its slot.
struct Names {
    retired: Option<Binding>,
    pending: Vec<Binding>,
}

fn names_of(history: &dyn History, backend: &dyn CopyBackend, lane: &Lane, item: &AreaItem) -> Result<Names> {
    let mut names = Names { retired: None, pending: vec![] };
    let path = match item.entry {
        AreaEntry::Slot { generation, .. } => Some(generation),
        AreaEntry::Prune => None,
        AreaEntry::Own | AreaEntry::Unknown => return Ok(names),
    };
    if let AreaEntry::Slot { .. } = item.entry
        && let Some(pending) = &lane.pending
        && pending.slotted().is_some_and(|slotted| Some(slotted.id) == path)
    {
        names.pending = pending.next.iter().chain(&pending.prior).map(|g| g.binding.clone()).collect();
    }
    if let Some(number) = backend.built_as(&item.binding)? {
        let head = history.head()?;
        if let Some(retired) = head.lanes.retired_generation(history.nodes(), lane.id, number)? {
            // A slot names the generation only at its own slot; the prune area's names are fresh, so it names every
            // retired generation that may have moved there.
            if path.is_none_or(|slot| slot == retired.slot) {
                names.retired = Some(retired.generation.binding);
            }
        }
    }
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
