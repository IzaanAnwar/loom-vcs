//! The directory backend's protocol steps, as lane code calls them.

use std::path::PathBuf;

use super::binding::{self, Entry, Place};
use super::holders::Scan;
use super::identity::Identity;
use super::settled;
use super::sys;
use super::watch;
use super::{DiskBackend, Look, Running, Under};
use crate::lanes::backend::{
    AreaItem, Capture, CopyBackend, CopyLock, Epoch, FreedAside, Holders, Located, Moved, PruneCapture, PruneRoot,
    RootRemoval, SavedAside, Size,
};
use crate::lanes::decide::Found;
use crate::lanes::decide::prune::Left;
use crate::lanes::decide::recovery::Evidence;
use crate::lanes::history::Trees;
use crate::lanes::ids::{CopyId, GenId, TreeId};
use crate::lanes::lane::{Binding, Gen, Pending, PendingKind, Retired};
use crate::{Error, Result};

impl CopyBackend for DiskBackend {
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
        self.look.end()?;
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

    fn entry_at_name(&self, place: &Binding) -> Result<Option<Binding>> {
        let copy = self.opened(place)?;
        let at = binding::AT_NAME.to_string();
        Ok(copy.identity_at(copy.at_name())?.map(|identity| Entry::Foreign { identity, at }.binding()))
    }

    fn capture(&mut self, trees: &mut dyn Trees, generation: &Gen, since: &TreeId, mode: Capture) -> Result<TreeId> {
        self.capture_generation(trees, generation, since, mode)
    }

    /// Starts one holder scan, on its own thread, of the copy's name and of its retired generations still in the area.
    fn look(&mut self, place: &Binding) -> Result<()> {
        self.look.end()?;
        self.look = Look::default();
        let wanted = Place::of(place)?;
        // A stats directory lost while the area was open is made again by opening the area afresh.
        let lost = self.copies.iter().find(|(_, c)| c.place == wanted).map(|(id, c)| (*id, c.area.stats_in_place()));
        if let Some((id, in_place)) = lost
            && !in_place?
        {
            self.copies.remove(&id);
            self.copy(place)?;
        }
        let Some(copy) = self.copies.values().find(|c| c.place == wanted).cloned() else { return Ok(()) };
        let mut under: Vec<Under> = retired_in(&copy)?
            .into_iter()
            .map(|(generation, identity, path)| Under { identity, retired: Some(generation), path })
            .collect();
        if let Some(live) = copy.identity_at(copy.at_name())? {
            under.push(Under { identity: live, retired: None, path: wanted.parent.join(&wanted.name) });
        }
        let roots: Vec<PathBuf> = under.iter().map(|u| u.path.clone()).collect();
        let scan = std::thread::spawn(move || Scan::of(&roots));
        self.look.running = Some(Running { scan, copy, under });
        Ok(())
    }

    fn looked(&mut self, _place: &Binding) -> Result<bool> {
        self.look.end()
    }

    /// Lists the watched generations still in the area, each marked held when the last look that ended saw a process
    /// holding it. Watches that are not whole are unknown, so every retired generation is watched again first.
    fn written(&self, place: &Binding) -> Result<Vec<(GenId, Epoch)>> {
        let wanted = Place::of(place)?;
        let Some(copy) = self.copies.values().find(|c| c.place == wanted) else { return Ok(vec![]) };
        let watches = copy.area.watches();
        let retired = retired_in(copy)?;
        if !watches.whole().map_err(Error::io("the watches"))? {
            watches.rebuild(retired.iter().map(|(generation, _, _)| *generation)).map_err(Error::io("the watches"))?;
        }
        let mut written = vec![];
        for (generation, _, _) in retired {
            let sightings =
                watches.of(generation).map_err(Error::io(format!("the watch on generation {generation}")))?;
            if let Some(sightings) = sightings {
                written.push((generation, watch::epoch(sightings, self.look.held.contains(&generation))));
            }
        }
        Ok(written)
    }

    /// Ends the generation's watch when the capture was listed with no holder in sight and none has been seen since.
    fn captured(&mut self, generation: &Gen, epoch: Epoch) -> Result<()> {
        let identity = binding::identity_of(&generation.binding)?;
        let watches = self.copy_of(&identity)?;
        let watches = watches.area.watches();
        let io = |e| Error::io(format!("the watch on generation {}", generation.id))(e);
        if watch::ends(epoch, watches.of(generation.id).map_err(io)?) {
            watches.end(generation.id).map_err(io)?;
        }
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

    fn locate(&mut self, place: &Binding, retired: &Retired) -> Result<Located> {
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
        root: &PruneRoot,
        _generation: &Gen,
        since: &TreeId,
        mode: Capture,
    ) -> Result<PruneCapture> {
        self.capture_retired(trees, root.held()?, since, mode)
    }

    fn set_aside_captured(
        &mut self,
        trees: &dyn Trees,
        root: &PruneRoot,
        _generation: &Gen,
        committed: &PruneCapture,
    ) -> Result<Vec<(String, Left)>> {
        self.set_aside_saved(trees, root.held()?, committed)
    }

    fn free_set_aside(&mut self, trees: &mut dyn Trees, place: &Binding) -> Result<FreedAside> {
        self.free_aside(trees, place)
    }

    fn saved_aside(&mut self, place: &Binding, saved: &[SavedAside]) -> Result<()> {
        self.record_saved_aside(place, saved)
    }

    fn root_in_place(&mut self, place: &Binding, root: &PruneRoot) -> Result<bool> {
        self.root_still_in_place(place, root.held()?)
    }

    fn remove_root(&mut self, place: &Binding, root: PruneRoot, generation: &Gen) -> Result<RootRemoval> {
        self.remove_retired_root(place, root.held()?, generation)
    }

    /// Strikes the build from the area's build log, only while the log names it with this generation's identity.
    fn forget_build(&mut self, place: &Binding, generation: &Gen) -> Result<()> {
        let copy = self.copy(place)?;
        let identity = binding::identity_of(&generation.binding)?;
        if copy.area.build_log()?.get(&generation.id) == Some(&Some(identity)) {
            copy.area.strike(generation.id, &identity)?;
        }
        Ok(())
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

/// The copy's generations loom built that are still in its area, each with its identity and path.
fn retired_in(copy: &super::Copy) -> Result<Vec<(GenId, Identity, PathBuf)>> {
    let mut retired = vec![];
    for (generation, made) in copy.area.build_log()? {
        if let Some(made) = made
            && let Some(at) = copy.area.path_of(&made, Some(generation))?
        {
            retired.push((generation, made, copy.area.path.join(at)));
        }
    }
    Ok(retired)
}

impl Look {
    /// Waits for a running look and acts on what it saw: each retired generation it saw held is watched again, and the
    /// files it found writable wait for their generation's next capture. Returns whether it found any in the live
    /// generation.
    pub(super) fn end(&mut self) -> Result<bool> {
        let Some(Running { scan, copy, under }) = self.running.take() else { return Ok(false) };
        let scan = scan.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let watches = copy.area.watches();
        let mut live_writable = false;
        for looked in &under {
            let writable = scan.writable(&looked.path);
            if !writable.is_empty() {
                live_writable |= looked.retired.is_none();
                self.writable.insert(looked.identity, writable);
            }
            let Some(generation) = looked.retired else { continue };
            if scan.holders(&looked.path).seen.is_empty() {
                continue;
            }
            let io = |e| Error::io(format!("the watch on generation {generation}"))(e);
            watches.set(generation, watches.of(generation).map_err(io)?.unwrap_or(0) + 1).map_err(io)?;
            self.held.insert(generation);
        }
        Ok(live_writable)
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
