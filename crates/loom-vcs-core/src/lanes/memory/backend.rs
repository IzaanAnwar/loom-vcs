//! The memory backend's protocol steps. Every step is atomic and durable at once, so crash cases are covered by the
//! model checker; these steps are what the engine's tests run.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::world::{AreaPath, During, Entry, Generation, State, binding, number_of};
use crate::lanes::backend::{AreaItem, Capture, CopyBackend, CopyLock, Epoch, HeldBy, Holder};
use crate::lanes::decide::Found;
use crate::lanes::decide::area::{AreaEntry, Logged};
use crate::lanes::decide::proof::{Evidence as ProofEvidence, Mounts};
use crate::lanes::decide::reclaim::Here;
use crate::lanes::decide::recovery::Evidence;
use crate::lanes::history::{FileBytes, Trees};
use crate::lanes::ids::{BootId, CopyId, GenId, TreeId};
use crate::lanes::lane::{Binding, Gen, Pending, PendingKind, Retired};
use crate::{Error, Result};

impl CopyBackend for State {
    fn boot(&self) -> Result<BootId> {
        Ok(self.boot)
    }

    fn place_for(&mut self, copy: CopyId, _name: &str) -> Result<Binding> {
        Ok(binding(copy.0))
    }

    fn lock_copy(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>> {
        let number = number_of(place)?;
        self.areas.entry(number).or_default();
        if !self.locked.borrow_mut().insert(number) {
            return Err(Error::Unavailable(format!("copy {number} is locked")));
        }
        Ok(Box::new(MemoryCopyLock { locked: self.locked.clone(), number }))
    }

    fn build(
        &mut self,
        trees: &mut dyn Trees,
        place: &Binding,
        generation: GenId,
        target: &TreeId,
        from: Option<&Gen>,
    ) -> Result<Option<Binding>> {
        if self.area_of(place)?.slots.contains_key(&generation) {
            return Ok(None);
        }
        let carried = match from {
            Some(from) => self.untracked_of(trees, from, target)?,
            None => BTreeMap::new(),
        };
        let identity = self.new_identity();
        let area = self.area_of_mut(place)?;
        area.log.insert(generation, identity);
        area.slots.insert(generation, Entry::Generation(identity));
        self.generations.insert(
            identity,
            Generation {
                base: target.clone(),
                files: carried,
                holders: vec![],
                id: Some(generation),
                epoch: Epoch(0),
                captured: Epoch(0),
                excluded: None,
            },
        );
        Ok(Some(binding(identity)))
    }

    fn act(&mut self, place: &Binding, pending: &Pending) -> Result<()> {
        let slotted = pending.slotted().ok_or_else(|| Error::Refused("a pending publish names no slot".into()))?;
        let area = self.area_of_mut(place)?;
        match pending.kind {
            PendingKind::Update => exchange(area.name.as_mut(), area.slots.get_mut(&slotted.id)),
            PendingKind::Create if area.name.is_none() => area.name = area.slots.remove(&slotted.id),
            PendingKind::Archive if !area.slots.contains_key(&slotted.id) => {
                if let Some(entry) = area.name.take() {
                    area.slots.insert(slotted.id, entry);
                }
            }
            PendingKind::Create | PendingKind::Archive => {}
        }
        Ok(())
    }

    fn swap_back(&mut self, place: &Binding, next: &Gen) -> Result<()> {
        let area = self.area_of_mut(place)?;
        exchange(area.name.as_mut(), area.slots.get_mut(&next.id));
        Ok(())
    }

    fn rename_back(&mut self, place: &Binding, archived: &Gen) -> Result<()> {
        let area = self.area_of_mut(place)?;
        if area.name.is_none() {
            area.name = area.slots.remove(&archived.id);
        }
        Ok(())
    }

    fn observe(&mut self, place: &Binding, pending: &Pending) -> Result<Evidence> {
        let slotted = pending.slotted().ok_or_else(|| Error::Refused("a pending publish names no slot".into()))?;
        let area = self.area_of(place)?;
        let (next, prior) = (pending.next.as_ref(), pending.prior.as_ref());
        Ok(Evidence {
            at_name: found(area.name, next, prior)?,
            in_slot: found(area.slots.get(&slotted.id).copied(), next, prior)?,
        })
    }

    fn observe_name(&mut self, place: &Binding, live: Option<&Gen>) -> Result<Found> {
        found(self.area_of(place)?.name, None, live)
    }

    fn capture(&mut self, trees: &mut dyn Trees, generation: &Gen, since: &TreeId, mode: Capture) -> Result<TreeId> {
        self.read_into(trees, &generation.binding, since, mode)
    }

    fn written(&self, place: &Binding) -> Result<Vec<(GenId, Epoch)>> {
        let area = self.area_of(place)?;
        let entries = area.name.iter().chain(area.slots.values()).chain(area.reclaim.values());
        let generations = entries.filter_map(|entry| self.generations.get(&entry.identity()));
        Ok(generations
            .filter(|generation| generation.epoch > generation.captured)
            .filter_map(|generation| generation.id.map(|id| (id, generation.epoch)))
            .collect())
    }

    fn captured(&mut self, generation: &Gen, epoch: Epoch) -> Result<()> {
        let generation = self.generation_mut(&generation.binding)?;
        generation.captured = generation.captured.max(epoch);
        Ok(())
    }

    fn archive_ignored(&mut self, trees: &mut dyn Trees, generation: &Gen) -> Result<Option<TreeId>> {
        let read = self.generation(&generation.binding)?;
        let mut edits: Vec<(String, Option<FileBytes>)> = vec![];
        for (path, bytes) in &read.files {
            let kept_aside = self.is_ignored(path) && !self.is_cache(path);
            if kept_aside && bytes.is_some() && trees.file(&read.base, path)?.is_none() {
                edits.push((path.clone(), bytes.clone()));
            }
        }
        if edits.is_empty() {
            return Ok(None);
        }
        let empty = trees.empty_tree()?;
        trees.edit(&empty, &edits).map(Some)
    }

    /// A backup keeps every file the entry holds, ignored ones too.
    fn capture_entry(&mut self, trees: &mut dyn Trees, entry: &Binding) -> Result<TreeId> {
        let Ok(read) = self.generation(entry) else { return trees.empty_tree() };
        let edits: Vec<_> = read.files.iter().map(|(path, bytes)| (path.clone(), bytes.clone())).collect();
        trees.edit(&read.base, &edits)
    }

    fn free_caches(&mut self, trees: &dyn Trees, generation: &Gen, tracked: &TreeId) -> Result<()> {
        let mut freed = vec![];
        for path in self.generation(&generation.binding)?.files.keys() {
            if self.is_cache(path) && trees.file(tracked, path)?.is_none() {
                freed.push(path.clone());
            }
        }
        let files = &mut self.generation_mut(&generation.binding)?.files;
        for path in freed {
            files.remove(&path);
        }
        Ok(())
    }

    fn area(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        let area = self.area_of(place)?;
        let mut items = vec![];
        for (generation, entry) in &area.slots {
            let logged = match (area.log.get(generation), entry) {
                (None, _) => Logged::No,
                (Some(identity), Entry::Generation(at)) if identity == at => Logged::SameIdentity,
                (Some(_), _) => Logged::OtherIdentity,
            };
            items.push(AreaItem {
                entry: AreaEntry::Slot { generation: *generation, logged },
                binding: entry.binding(),
            });
        }
        for (generation, entry) in &area.reclaim {
            items.push(AreaItem { entry: AreaEntry::Reclaim(*generation), binding: entry.binding() });
        }
        Ok(items)
    }

    fn unsettled(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        let items = self.area(place)?;
        let current: BTreeMap<AreaPath, u64> =
            items.iter().filter_map(|item| Some((AreaPath::of(item.entry)?, number_of(&item.binding).ok()?))).collect();
        let settled = &mut self.area_of_mut(place)?.settled;
        settled.retain(|path, identity| current.get(path) == Some(identity));
        Ok(items
            .into_iter()
            .filter(|item| AreaPath::of(item.entry).is_none_or(|path| !settled.contains_key(&path)))
            .collect())
    }

    fn settle(&mut self, place: &Binding, item: &AreaItem) -> Result<()> {
        let identity = number_of(&item.binding)?;
        if let Some(path) = AreaPath::of(item.entry) {
            self.area_of_mut(place)?.settled.insert(path, identity);
        }
        Ok(())
    }

    fn built_as(&self, entry: &Binding) -> Result<Option<GenId>> {
        Ok(self.generations.get(&number_of(entry)?).and_then(|generation| generation.id))
    }

    fn same_entry(&self, entry: &Binding, generation: &Binding) -> Result<bool> {
        Ok(number_of(entry)? == number_of(generation)?)
    }

    fn remove_build(&mut self, place: &Binding, generation: GenId, entry: &Binding) -> Result<()> {
        let expected = number_of(entry)?;
        let slots = &mut self.area_of_mut(place)?.slots;
        if slots.get(&generation) == Some(&Entry::Generation(expected)) {
            slots.remove(&generation);
            self.generations.remove(&expected);
        }
        Ok(())
    }

    fn find_retired(&mut self, place: &Binding, retired: &Retired) -> Result<(Here, Here)> {
        let area = self.area_of(place)?;
        let identity = number_of(&retired.generation.binding)?;
        let here = |entry: Option<&Entry>| match entry {
            None => Here::Absent,
            Some(Entry::Generation(at)) if *at == identity => Here::It,
            Some(_) => Here::Foreign,
        };
        Ok((here(area.slots.get(&retired.slot)), here(area.reclaim.get(&retired.generation.id))))
    }

    fn move_to_reclaim(&mut self, place: &Binding, retired: &Retired) -> Result<()> {
        let area = self.area_of_mut(place)?;
        if !area.reclaim.contains_key(&retired.generation.id)
            && let Some(entry) = area.slots.remove(&retired.slot)
        {
            area.reclaim.insert(retired.generation.id, entry);
        }
        Ok(())
    }

    fn move_back_from_reclaim(&mut self, place: &Binding, retired: &Retired) -> Result<()> {
        let area = self.area_of_mut(place)?;
        if !area.slots.contains_key(&retired.slot)
            && let Some(entry) = area.reclaim.remove(&retired.generation.id)
        {
            area.slots.insert(retired.slot, entry);
        }
        Ok(())
    }

    fn holders(&mut self, generation: &Gen) -> Result<Vec<Holder>> {
        let holders = &self.generation(&generation.binding)?.holders;
        Ok(holders.iter().filter(|h| h.how != HeldBy::Mount).cloned().collect())
    }

    /// Memory excludes writers as Linux leases do: a write after this breaks the exclusion, and is seen.
    fn exclude_writers(&mut self, generation: &Gen) -> Result<()> {
        self.generation_mut(&generation.binding)?.excluded = Some(false);
        Ok(())
    }

    fn admit_writers(&mut self, generation: &Gen) -> Result<()> {
        if let Ok(read) = self.generation_mut(&generation.binding) {
            read.excluded = None;
        }
        Ok(())
    }

    /// Memory knows every holder exactly, as Linux leases know every open file.
    fn prove(&mut self, generation: &Gen, _retired: &Retired) -> Result<ProofEvidence> {
        self.run_scheduled(During::Prove)?;
        let read = self.generation(&generation.binding)?;
        let mounted = read.holders.iter().any(|h| h.how == HeldBy::Mount);
        let open = read.holders.iter().any(|h| h.how != HeldBy::Mount);
        let mounts = if mounted { Mounts::Held } else { Mounts::None };
        let (all_leased, broken) = match read.excluded {
            Some(broken) => (true, broken || open),
            None => (false, open),
        };
        Ok(ProofEvidence::Lease { all_leased, broken, mounts })
    }

    /// Unlinks only while writers are still excluded: a write since `exclude` leaves the generation for the next
    /// attempt, which captures it.
    fn unlink(&mut self, place: &Binding, generation: &Gen) -> Result<()> {
        self.run_scheduled(During::Unlink)?;
        if self.generation(&generation.binding)?.excluded != Some(false) {
            return Ok(());
        }
        let identity = number_of(&generation.binding)?;
        let reclaim = &mut self.area_of_mut(place)?.reclaim;
        if reclaim.get(&generation.id) == Some(&Entry::Generation(identity)) {
            reclaim.remove(&generation.id);
            self.generations.remove(&identity);
        }
        Ok(())
    }
}

impl State {
    /// What a generation holds, as a tree: its tracked files and its untracked files that are not ignored. An ignore
    /// rule never hides a tracked file, as in git. A deleted file loom may have removed keeps its bytes in `since`.
    fn read_into(&self, trees: &mut dyn Trees, entry: &Binding, since: &TreeId, mode: Capture) -> Result<TreeId> {
        let read = self.generation(entry)?;
        let mut edits: Vec<(String, Option<FileBytes>)> = vec![];
        for (path, bytes) in &read.files {
            if self.is_ignored(path) && trees.file(&read.base, path)?.is_none() {
                continue;
            }
            let value = match bytes {
                None if self.loom_may_have_removed(path, mode) => trees.file(since, path)?,
                bytes => bytes.clone(),
            };
            edits.push((path.clone(), value));
        }
        trees.edit(&read.base, &edits)
    }

    fn loom_may_have_removed(&self, path: &str, mode: Capture) -> bool {
        match mode {
            Capture::Live => false,
            Capture::Retired => self.is_cache(path),
            Capture::Unlinking => true,
        }
    }

    /// The untracked and ignored files of `from` that a new generation of `target` carries: every file written there
    /// that neither `from`'s base nor `target` tracks.
    fn untracked_of(
        &self,
        trees: &dyn Trees,
        from: &Gen,
        target: &TreeId,
    ) -> Result<BTreeMap<String, Option<FileBytes>>> {
        let read = self.generation(&from.binding)?;
        let mut carried = BTreeMap::new();
        for (path, bytes) in &read.files {
            let Some(bytes) = bytes else { continue };
            if trees.file(&read.base, path)?.is_none() && trees.file(target, path)?.is_none() {
                carried.insert(path.clone(), Some(bytes.clone()));
            }
        }
        Ok(carried)
    }
}

struct MemoryCopyLock {
    locked: Rc<RefCell<BTreeSet<u64>>>,
    number: u64,
}

impl CopyLock for MemoryCopyLock {}

impl Drop for MemoryCopyLock {
    fn drop(&mut self) {
        self.locked.borrow_mut().remove(&self.number);
    }
}

fn exchange(a: Option<&mut Entry>, b: Option<&mut Entry>) {
    if let (Some(a), Some(b)) = (a, b) {
        std::mem::swap(a, b);
    }
}

fn found(entry: Option<Entry>, next: Option<&Gen>, prior: Option<&Gen>) -> Result<Found> {
    let is = |g: Option<&Gen>, identity: u64| -> Result<bool> {
        Ok(match g {
            Some(g) => number_of(&g.binding)? == identity,
            None => false,
        })
    };
    Ok(match entry {
        None => Found::Absent,
        Some(Entry::Generation(identity)) if is(next, identity)? => Found::Next,
        Some(Entry::Generation(identity)) if is(prior, identity)? => Found::Prior,
        Some(_) => Found::Foreign,
    })
}
