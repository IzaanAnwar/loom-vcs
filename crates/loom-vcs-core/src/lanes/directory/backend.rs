//! The directory backend's protocol steps, as lane code calls them.

use super::DirectoryBackend;
use super::binding::{self, Place};
use super::identity::Identity;
use super::settled;
use super::sys;
use crate::lanes::backend::{
    AreaItem, Capture, CaptureSet, CopyBackend, CopyLock, Epoch, Holders, Moved, PruneCapture, RootRemoval, Size,
};
use crate::lanes::decide::Found;
use crate::lanes::decide::prune::{Left, Location};
use crate::lanes::decide::recovery::Evidence;
use crate::lanes::history::Trees;
use crate::lanes::ids::{CopyId, GenId, TreeId};
use crate::lanes::lane::{Binding, Gen, Pending, PendingKind, Retired};
use crate::{Error, Result};

impl CopyBackend for DirectoryBackend {
    fn place_for(&mut self, copy: CopyId, name: &str) -> Result<Binding> {
        check_name(name)?;
        let area = self.settings.areas.join(copy.to_string());
        Ok(Place { parent: self.settings.copies.clone(), name: name.to_string(), area }.binding())
    }

    fn lock_copy(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>> {
        Ok(Box::new(self.copy(place)?.area.lock()?))
    }

    fn build(
        &mut self,
        trees: &mut dyn Trees,
        place: &Binding,
        generation: GenId,
        target: &TreeId,
        from: Option<&Gen>,
    ) -> Result<Option<Binding>> {
        self.build_generation(trees, place, generation, target, from)
    }

    fn act(&mut self, place: &Binding, pending: &Pending) -> Result<()> {
        let copy = self.copy(place)?;
        let ((name_dir, name), (slots, slot)) = (copy.at_name(), copy.slot(pending.slot));
        let acted = match pending.kind {
            PendingKind::Update => slots.exchange(&slot, name_dir, &name),
            PendingKind::Create => slots.rename_no_replace(&slot, name_dir, &name),
            PendingKind::Archive => name_dir.rename_no_replace(&name, slots, &slot),
        };
        tolerate(acted)
    }

    fn swap_back(&mut self, place: &Binding, next: &Gen) -> Result<()> {
        let copy = self.copy(place)?;
        let ((name_dir, name), (slots, slot)) = (copy.at_name(), copy.slot(next.id));
        tolerate(slots.exchange(&slot, name_dir, &name))
    }

    fn rename_back(&mut self, place: &Binding, slot: GenId) -> Result<()> {
        let copy = self.copy(place)?;
        let ((name_dir, name), (slots, slot)) = (copy.at_name(), copy.slot(slot));
        tolerate(slots.rename_no_replace(&slot, name_dir, &name))
    }

    fn observe(&mut self, place: &Binding, pending: &Pending) -> Result<Evidence> {
        let copy = self.copy(place)?;
        flush_places(&copy)?;
        let (next, prior) = (identity(pending.next.as_ref())?, identity(pending.prior.as_ref())?);
        let at_name = found(copy.identity_at(copy.at_name())?, next, prior);
        let in_slot = found(copy.identity_at(copy.slot(pending.slot))?, next, prior);
        Ok(Evidence { at_name, in_slot })
    }

    fn observe_name(&mut self, place: &Binding, live: Option<&Gen>) -> Result<Found> {
        let copy = self.copy(place)?;
        flush_places(&copy)?;
        Ok(found(copy.identity_at(copy.at_name())?, None, identity(live)?))
    }

    fn capture(&mut self, trees: &mut dyn Trees, generation: &Gen, since: &TreeId, mode: Capture) -> Result<TreeId> {
        self.capture_generation(trees, generation, since, mode)
    }

    fn archive_ignored(&mut self, trees: &mut dyn Trees, generation: &Gen) -> Result<Option<TreeId>> {
        self.archive_generation(trees, generation)
    }

    /// A directory cannot tell which generations were written since a capture without a walk, so it lists every
    /// generation loom built that is still in its area, each at the same epoch: a capture of one that holds nothing
    /// new changes nothing.
    fn written(&self, place: &Binding) -> Result<Vec<(GenId, Epoch)>> {
        let wanted = Place::of(place)?;
        let Some(copy) = self.copies.values().find(|c| c.place == wanted) else { return Ok(vec![]) };
        let mut written = vec![];
        for (generation, made) in copy.area.build_log()? {
            let Some(made) = made else { continue };
            if copy.area.path_of(&made, Some(generation))?.is_some() {
                written.push((generation, Epoch(0)));
            }
        }
        Ok(written)
    }

    /// Nothing to record: every generation stays listed.
    fn captured(&mut self, _generation: &Gen, _epoch: Epoch) -> Result<()> {
        Ok(())
    }

    fn area(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        self.copy(place)?.area.items()
    }

    fn unsettled(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        settled::unsettled(&self.copy(place)?.area)
    }

    fn settle(&mut self, place: &Binding, item: &AreaItem) -> Result<()> {
        settled::settle(&self.copy(place)?.area, item)
    }

    fn same_entry(&self, entry: &Binding, generation: &Binding) -> Result<bool> {
        Ok(binding::identity_of(entry)? == binding::identity_of(generation)?)
    }

    fn capture_entry(&mut self, trees: &mut dyn Trees, entry: &Binding) -> Result<TreeId> {
        self.capture_foreign(trees, entry)
    }

    fn lock_prune(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>> {
        Ok(Box::new(self.copy(place)?.area.lock_prune()?))
    }

    fn holders(&mut self, generation: &Gen) -> Result<Holders> {
        self.generation_holders(generation)
    }

    fn locate(&mut self, place: &Binding, retired: &Retired) -> Result<(Location, String)> {
        self.locate_retired(place, retired)
    }

    fn move_to_prune(&mut self, place: &Binding, retired: &Retired) -> Result<Moved> {
        self.move_retired(place, retired)
    }

    fn fence(&mut self, place: &Binding) -> Result<()> {
        self.fence_area(place)
    }

    fn capture_for_prune(
        &mut self,
        trees: &mut dyn Trees,
        generation: &Gen,
        since: &TreeId,
        mode: Capture,
    ) -> Result<PruneCapture> {
        self.capture_retired(trees, generation, since, mode)
    }

    fn remove_captured(&mut self, generation: &Gen, set: &CaptureSet) -> Result<Vec<(String, Left)>> {
        self.remove_saved(generation, set)
    }

    fn remove_root(&mut self, place: &Binding, generation: &Gen) -> Result<RootRemoval> {
        self.remove_retired_root(place, generation)
    }

    fn size(&mut self, generation: &Gen) -> Result<Size> {
        self.generation_size(generation)
    }
}

/// A copy's name is one directory entry: no separator, no `.` or `..`, nothing that hides it.
fn check_name(name: &str) -> Result<()> {
    let refused = |why: &str| Err(Error::Refused(format!("{name:?} cannot name a copy: {why}")));
    if name.is_empty() || name == "." || name == ".." {
        return refused("it names no entry");
    }
    if name.contains('/') || name.contains('\0') {
        return refused("it holds a separator");
    }
    if name.starts_with('.') {
        return refused("a name starting with a dot is hidden");
    }
    Ok(())
}

/// An act that failed is not an error: the observation that follows judges what happened.
fn tolerate(acted: std::io::Result<()>) -> Result<()> {
    match acted {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::EEXIST | libc::ENOTEMPTY | libc::ENOTDIR)) => {
            Ok(())
        }
        Err(e) => Err(Error::io("publish")(e)),
    }
}

/// Flushes the copy's parent and its slots, so what an observation sees is what a power cut keeps.
fn flush_places(copy: &super::Copy) -> Result<()> {
    let io = |e| Error::io("flush the copy's places")(e);
    copy.parent.sync().map_err(io)?;
    copy.area.slots.sync().map_err(io)?;
    sys::fence(&copy.parent).map_err(io)
}

fn identity(generation: Option<&Gen>) -> Result<Option<Identity>> {
    generation.map(|g| binding::identity_of(&g.binding)).transpose()
}

fn found(at: Option<Identity>, next: Option<Identity>, prior: Option<Identity>) -> Found {
    match at {
        None => Found::Absent,
        Some(at) if Some(at) == next => Found::Next,
        Some(at) if Some(at) == prior => Found::Prior,
        Some(_) => Found::Foreign,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_name_is_one_visible_entry() {
        for name in ["main", "feature-1", "a b", "ü"] {
            assert!(check_name(name).is_ok(), "{name}");
        }
        for name in ["", ".", "..", "a/b", ".hidden", "a\0b"] {
            assert!(check_name(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn an_identity_is_next_prior_or_foreign() {
        let id = |ino| Identity { area: super::super::identity::AreaId([1; 16]), ino, birth: sys::Time::default() };
        assert_eq!(found(None, Some(id(1)), Some(id(2))), Found::Absent);
        assert_eq!(found(Some(id(1)), Some(id(1)), Some(id(2))), Found::Next);
        assert_eq!(found(Some(id(2)), Some(id(1)), Some(id(2))), Found::Prior);
        assert_eq!(found(Some(id(3)), Some(id(1)), Some(id(2))), Found::Foreign);
    }
}
