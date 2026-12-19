//! The memory backend's protocol steps. Every step is atomic and durable at once, so crash cases are covered by the
//! model checker; these steps are what the engine's tests run.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::world::{AreaPath, During, Entry, Generation, State, binding, number_of};
use crate::lanes::backend::{
    AreaItem, Bytes, Capture, CaptureSet, CopyBackend, CopyLock, Epoch, Holders, Measure, Moved, RootRemoval,
};
use crate::lanes::decide::Found;
use crate::lanes::decide::area::{AreaEntry, Logged};
use crate::lanes::decide::prune::{Captured, Left, Location};
use crate::lanes::decide::recovery::Evidence;
use crate::lanes::history::{FileBytes, Trees};
use crate::lanes::ids::{CopyId, GenId, TreeId};
use crate::lanes::lane::{Binding, Gen, Pending, PendingKind, Retired};
use crate::{Error, Result};

/// The identity a memory capture gives the base: its files are in the store already.
const BASE: &[u8] = b"base";

impl CopyBackend for State {
    fn place_for(&mut self, copy: CopyId, _name: &str) -> Result<Binding> {
        Ok(binding(copy.0))
    }

    fn lock_copy(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>> {
        let number = number_of(place)?;
        self.areas.entry(number).or_default();
        take_lock(&self.locked, number, "copy")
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
        self.generations.insert(identity, Generation::new(target.clone(), carried, Some(generation)));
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
        let entries = area.name.iter().chain(area.slots.values()).chain(area.prune.values());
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
        for entry in area.prune.values() {
            items.push(AreaItem { entry: AreaEntry::Prune, binding: entry.binding() });
        }
        Ok(items)
    }

    fn unsettled(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        let items = self.area(place)?;
        let paths: Vec<Option<AreaPath>> = items.iter().map(|item| self.path_of(place, item)).collect::<Result<_>>()?;
        let current: BTreeMap<AreaPath, u64> = paths
            .iter()
            .zip(&items)
            .filter_map(|(path, item)| Some(((*path)?, number_of(&item.binding).ok()?)))
            .collect();
        let settled = &mut self.area_of_mut(place)?.settled;
        settled.retain(|path, identity| current.get(path) == Some(identity));
        Ok(items
            .into_iter()
            .zip(paths)
            .filter(|(_, path)| path.is_none_or(|path| !settled.contains_key(&path)))
            .map(|(item, _)| item)
            .collect())
    }

    fn settle(&mut self, place: &Binding, item: &AreaItem) -> Result<()> {
        let identity = number_of(&item.binding)?;
        if let Some(path) = self.path_of(place, item)? {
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

    fn lock_prune(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>> {
        take_lock(&self.prune_locked, number_of(place)?, "prune of copy")
    }

    /// Memory sees every holder.
    fn holders(&mut self, generation: &Gen) -> Result<Holders> {
        Ok(Holders { seen: self.generation(&generation.binding)?.holders.clone(), complete: true })
    }

    fn locate(&mut self, place: &Binding, retired: &Retired) -> Result<(Location, String)> {
        self.run_scheduled(During::Locate)?;
        let it = Entry::Generation(number_of(&retired.generation.binding)?);
        let area = self.area_of(place)?;
        if area.slots.get(&retired.slot) == Some(&it) {
            return Ok((Location::Slot, format!("slots/{}", retired.slot)));
        }
        let Some((name, _)) = area.prune.iter().find(|(_, entry)| **entry == it) else {
            return Ok((Location::Nowhere, String::new()));
        };
        let empty = self.generation(&retired.generation.binding)?.is_empty();
        Ok((Location::Prune { empty }, format!("prune/{name:x}")))
    }

    fn move_to_prune(&mut self, place: &Binding, retired: &Retired) -> Result<Moved> {
        self.run_scheduled(During::Move)?;
        let it = Entry::Generation(number_of(&retired.generation.binding)?);
        let name = self.new_identity();
        let area = self.area_of_mut(place)?;
        let Some(moved) = area.slots.remove(&retired.slot) else { return Ok(Moved::Gone) };
        if moved == it {
            area.prune.insert(name, moved);
            return Ok(Moved::Moved);
        }
        if let Some(taken) = area.slots.insert(retired.slot, moved) {
            area.slots.insert(retired.slot, taken);
            area.prune.insert(name, moved);
            return Ok(Moved::Mismatch { found: moved.binding(), at: Some(format!("prune/{name:x}")) });
        }
        Ok(Moved::Mismatch { found: moved.binding(), at: None })
    }

    fn fence(&mut self, _place: &Binding) -> Result<()> {
        self.run_scheduled(During::Fence)
    }

    /// Reads the generation as `capture` does, and lists each written file by its stamp. A write during the read
    /// leaves that file out of what is removed.
    fn capture_for_prune(
        &mut self,
        trees: &mut dyn Trees,
        generation: &Gen,
        since: &TreeId,
        mode: Capture,
    ) -> Result<(TreeId, CaptureSet)> {
        let before = self.generation(&generation.binding)?.stamps.clone();
        let tree = self.read_into(trees, &generation.binding, since, mode)?;
        self.run_scheduled(During::Read)?;
        let read = self.generation(&generation.binding)?;
        let mut set = CaptureSet::default();
        if !read.base_removed {
            set.entries.insert(BASE.into(), Captured::Saved { ctime: 0 });
        }
        for (path, bytes) in &read.files {
            let Some(stamp) = read.stamps.get(path).copied() else { continue };
            if bytes.is_none() {
                continue;
            }
            let captured = if read.unreadable.contains(path) {
                Captured::Left(Left::Unreadable)
            } else if before.get(path) != Some(&stamp) {
                Captured::Left(Left::Unstable)
            } else {
                Captured::Saved { ctime: i128::from(stamp) }
            };
            if let Captured::Left(why) = captured {
                set.left.push((path.clone(), why));
            }
            set.entries.insert(file_key(path, stamp), captured);
        }
        Ok((tree, set))
    }

    fn remove_captured(&mut self, generation: &Gen, set: &CaptureSet) -> Result<Vec<(String, Left)>> {
        self.run_scheduled(During::Walk)?;
        let read = self.generation_mut(&generation.binding)?;
        let mut left = vec![];
        let mut removed = vec![];
        for (path, bytes) in &read.files {
            let Some(stamp) = read.stamps.get(path).copied() else {
                removed.push(path.clone());
                continue;
            };
            if bytes.is_none() {
                removed.push(path.clone());
                continue;
            }
            match set.entries.get(&file_key(path, stamp)) {
                Some(Captured::Saved { .. }) => removed.push(path.clone()),
                Some(Captured::Left(why)) => left.push((path.clone(), *why)),
                None if set.entries.keys().any(|key| key.starts_with(&path_prefix(path))) => {
                    left.push((path.clone(), Left::ChangedAfterCapture));
                }
                None => left.push((path.clone(), Left::UnknownIdentity)),
            }
        }
        for path in removed {
            read.files.remove(&path);
            read.stamps.remove(&path);
        }
        if set.entries.contains_key(BASE) {
            read.base_removed = true;
        }
        Ok(left)
    }

    fn remove_root(&mut self, place: &Binding, generation: &Gen) -> Result<RootRemoval> {
        self.run_scheduled(During::RemoveRoot)?;
        let identity = number_of(&generation.binding)?;
        let it = Entry::Generation(identity);
        let Some(name) = self.area_of(place)?.prune.iter().find(|(_, entry)| **entry == it).map(|(n, _)| *n) else {
            return Ok(RootRemoval::Gone);
        };
        if !self.generation(&generation.binding)?.is_empty() {
            return Ok(RootRemoval::NotEmpty);
        }
        self.area_of_mut(place)?.prune.remove(&name);
        self.generations.remove(&identity);
        Ok(RootRemoval::Removed)
    }

    /// The bytes written over the base: the base itself is shared with the store.
    fn size(&mut self, generation: &Gen) -> Result<Bytes> {
        let read = self.generation(&generation.binding)?;
        let n = read.files.values().flatten().map(|bytes| bytes.len() as u64).sum();
        Ok(Bytes { n, how: Measure::Unshared })
    }
}

/// A file's identity in a memory capture: its path and its stamp.
fn file_key(path: &str, stamp: u64) -> Box<[u8]> {
    let mut key = path_prefix(path);
    key.extend(stamp.to_be_bytes());
    key.into()
}

fn path_prefix(path: &str) -> Vec<u8> {
    let mut key = b"file:".to_vec();
    key.extend(path.as_bytes());
    key.push(0);
    key
}

fn take_lock(locked: &Rc<RefCell<BTreeSet<u64>>>, number: u64, what: &str) -> Result<Box<dyn CopyLock>> {
    if !locked.borrow_mut().insert(number) {
        return Err(Error::Unavailable(format!("{what} {number} is locked")));
    }
    Ok(Box::new(MemoryCopyLock { locked: locked.clone(), number }))
}

impl State {
    /// What a generation holds, as a tree: its tracked files and its untracked files that are not ignored. An ignore
    /// rule never hides a tracked file, as in git. Once a prune may have removed files, what is absent keeps its bytes
    /// in `since`, so the read starts from `since` and applies only what is there.
    fn read_into(&self, trees: &mut dyn Trees, entry: &Binding, since: &TreeId, mode: Capture) -> Result<TreeId> {
        let read = self.generation(entry)?;
        let mut edits: Vec<(String, Option<FileBytes>)> = vec![];
        for (path, bytes) in &read.files {
            if self.is_ignored(path) && trees.file(&read.base, path)?.is_none() {
                continue;
            }
            if mode == Capture::AfterRemovalBegan && bytes.is_none() {
                continue;
            }
            edits.push((path.clone(), bytes.clone()));
        }
        let from = if mode == Capture::AfterRemovalBegan { since } else { &read.base };
        trees.edit(from, &edits)
    }

    /// Where an area entry is: its slot, or its name in the prune area, found by identity.
    fn path_of(&self, place: &Binding, item: &AreaItem) -> Result<Option<AreaPath>> {
        Ok(match item.entry {
            AreaEntry::Slot { generation, .. } => Some(AreaPath::Slot(generation)),
            AreaEntry::Prune => {
                let identity = number_of(&item.binding)?;
                let prune = &self.area_of(place)?.prune;
                prune.iter().find(|(_, entry)| entry.identity() == identity).map(|(name, _)| AreaPath::Prune(*name))
            }
            AreaEntry::Own | AreaEntry::Unknown => None,
        })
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
