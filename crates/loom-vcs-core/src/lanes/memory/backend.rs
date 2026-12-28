//! The memory backend's protocol steps. Every step is atomic and durable at once, so a crash can fall only between two
//! steps, where the engine's tests stop a run; power cuts that undo part of a step are the model's to explore.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::time::Instant;

use super::journal::{Entries, MemoryJournal};
use super::world::{Area, AreaPath, During, Entry, Generation, State, binding, number_of};
use crate::lanes::backend::{
    AreaItem, Bytes, Capture, CaptureSet, CopyBackend, CopyLock, Epoch, Holders, Measure, Moved, PruneCapture,
    RootRemoval, Size,
};
use crate::lanes::decide::Found;
use crate::lanes::decide::area::{AreaEntry, Logged};
use crate::lanes::decide::prune::{self, Captured, Held, Left, Location, Met, Read, Stat};
use crate::lanes::decide::recovery::Evidence;
use crate::lanes::history::{File, FileBytes, FileKind, Trees};
use crate::lanes::ids::{CopyId, GenId, TreeId};
use crate::lanes::journal::{FileJournal, Journal};
use crate::lanes::lane::{Binding, Gen, Pending, PendingKind, Retired};
use crate::{Error, Result};

/// The identity a memory capture gives the base: its files are in the store already.
const BASE: &[u8] = b"base";

impl CopyBackend for State {
    fn place_for(&mut self, copy: CopyId, _name: &str) -> Result<Binding> {
        Ok(binding(copy.0))
    }

    /// One process holds memory, so a held lock is never let go during a wait: a bounded one is busy at once. The
    /// holder makes the copy's area if it is gone, and with journal files its directory, but never a journal.
    fn lock_copy(&mut self, place: &Binding, until: Option<Instant>) -> Result<Box<dyn CopyLock>> {
        let number = number_of(place)?;
        let lock = match (take_lock(&self.locked, number, "copy"), until) {
            (Err(Error::Unavailable(why)), Some(_)) => return Err(Error::Busy(why)),
            (lock, _) => lock?,
        };
        self.areas.entry(number).or_default();
        if let Some(dir) = self.journal_dir(number) {
            std::fs::create_dir_all(&dir).map_err(Error::io(dir.display()))?;
        }
        Ok(lock)
    }

    fn make_journal(&mut self, place: &Binding) -> Result<()> {
        let number = number_of(place)?;
        match self.journal_dir(number) {
            Some(dir) => FileJournal::make(&dir).map(drop),
            None => {
                self.journals.entry(number).or_default();
                Ok(())
            }
        }
    }

    /// Only opens: a journal that was never made, or was lost, reads as `Unknown`.
    fn journal(&mut self, place: &Binding, until: Option<Instant>) -> Result<Box<dyn Journal>> {
        let number = number_of(place)?;
        if let Some(dir) = self.journal_dir(number) {
            return Ok(Box::new(FileJournal::at(&dir).until(until)));
        }
        let entries = match self.journals.get(&number) {
            Some(entries) => entries.clone(),
            None => Rc::new(RefCell::new(Entries::lost())),
        };
        Ok(Box::new(MemoryJournal(entries)))
    }

    fn build(
        &mut self,
        trees: &mut dyn Trees,
        place: &Binding,
        generation: GenId,
        target: &TreeId,
        from: Option<&Gen>,
    ) -> Result<Option<Binding>> {
        self.run_scheduled_on(During::Allocate, Some(generation))?;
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
        area.built.insert(identity, generation);
        area.slots.insert(generation, Entry::Generation(identity));
        let built = Generation { area: Some(number_of(place)?), ..Generation::new(target.clone(), carried) };
        self.generations.insert(identity, built);
        self.run_scheduled_on(During::Occupy, Some(generation))?;
        Ok(Some(binding(identity)))
    }

    fn act(&mut self, place: &Binding, pending: &Pending) -> Result<()> {
        let slot = pending.slot;
        let area = self.area_of_mut(place)?;
        match pending.kind {
            PendingKind::Update => exchange(area.name.as_mut(), area.slots.get_mut(&slot)),
            PendingKind::Create if area.name.is_none() => area.name = area.slots.remove(&slot),
            PendingKind::Archive if !area.slots.contains_key(&slot) => {
                if let Some(entry) = area.name.take() {
                    area.slots.insert(slot, entry);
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

    fn rename_back(&mut self, place: &Binding, slot: GenId) -> Result<()> {
        let area = self.area_of_mut(place)?;
        if area.name.is_none() {
            area.name = area.slots.remove(&slot);
        }
        Ok(())
    }

    fn observe(&mut self, place: &Binding, pending: &Pending) -> Result<Evidence> {
        let area = self.area_of(place)?;
        let (next, prior) = (pending.next.as_ref(), pending.prior.as_ref());
        Ok(Evidence {
            at_name: found(area.name, next, prior)?,
            in_slot: found(area.slots.get(&pending.slot).copied(), next, prior)?,
        })
    }

    fn observe_name(&mut self, place: &Binding, live: Option<&Gen>) -> Result<Found> {
        found(self.area_of(place)?.name, None, live)
    }

    fn entry_at_name(&self, place: &Binding) -> Result<Option<Binding>> {
        Ok(self.area_of(place)?.name.map(Entry::binding))
    }

    fn capture(&mut self, trees: &mut dyn Trees, generation: &Gen, since: &TreeId, mode: Capture) -> Result<TreeId> {
        self.read_into(trees, &generation.binding, since, mode)
    }

    /// Reads only the hinted paths of what was written since the build: every other path holds what `since` holds.
    fn capture_paths(
        &mut self,
        trees: &mut dyn Trees,
        generation: &Gen,
        since: &TreeId,
        paths: &BTreeSet<String>,
    ) -> Result<TreeId> {
        let read = self.generation(&generation.binding)?;
        let hinted = |path: &str| {
            paths
                .iter()
                .any(|hint| path == hint || path.strip_prefix(hint.as_str()).is_some_and(|r| r.starts_with('/')))
        };
        let mut edits: Vec<(String, Option<File>)> = vec![];
        for (path, bytes) in read.files.iter().filter(|(path, _)| hinted(path)) {
            self.reads.set(self.reads.get() + 1);
            if self.is_ignored(path) && trees.file(&read.base, path)?.is_none() {
                continue;
            }
            match read.unreadable.contains(path) {
                true => edits.push((path.clone(), trees.file(since, path)?)),
                false => edits.push((path.clone(), as_written(trees, &read.base, path, bytes)?)),
            }
        }
        trees.edit(since, &edits)
    }

    /// Only this copy's generations written since their last saved capture are looked at; the build log, not the
    /// entry, says which number each was built under.
    fn written(&self, place: &Binding) -> Result<Vec<(GenId, Epoch)>> {
        let area = self.area_of(place)?;
        let Some(dirty) = self.dirty.get(&number_of(place)?) else { return Ok(vec![]) };
        self.visits.set(self.visits.get() + dirty.len() as u64);
        Ok(dirty
            .iter()
            .filter_map(|identity| Some((*area.built.get(identity)?, self.generations.get(identity)?)))
            .filter(|(_, generation)| generation.epoch > generation.captured)
            .map(|(id, generation)| (id, generation.epoch))
            .collect())
    }

    fn captured(&mut self, generation: &Gen, epoch: Epoch) -> Result<()> {
        self.run_scheduled(During::Captured)?;
        let identity = number_of(&generation.binding)?;
        let generation = self.generation_mut(&generation.binding)?;
        generation.captured = generation.captured.max(epoch);
        if generation.captured >= generation.epoch
            && let Some(area) = generation.area
        {
            self.forget_dirty(area, identity);
        }
        Ok(())
    }

    /// A backup keeps every file the entry holds, ignored ones too. Only an entry gone since it was listed backs up
    /// empty; any other failure is returned, never hidden behind an empty backup.
    fn capture_entry(&mut self, trees: &mut dyn Trees, entry: &Binding) -> Result<TreeId> {
        let read = match self.generation(entry) {
            Ok(read) => read,
            Err(Error::NotFound(_)) => return trees.empty_tree(),
            Err(other) => return Err(other),
        };
        let mut edits = vec![];
        for (path, bytes) in &read.files {
            edits.push((path.clone(), as_written(trees, &read.base, path, bytes)?));
        }
        trees.edit(&read.base, &edits)
    }

    fn area(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        let area = self.area_of(place)?;
        self.visits.set(self.visits.get() + (area.slots.len() + area.prune.len()) as u64);
        let slots = area.slots.iter().map(|(generation, entry)| slot_item(area, *generation, *entry));
        let prune = area.prune.values().map(|entry| AreaItem { entry: AreaEntry::Prune, binding: entry.binding() });
        Ok(slots.chain(prune).collect())
    }

    /// Only the paths whose entry changed since a sweep judged them are looked at.
    fn unsettled(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        let area = self.area_of_mut(place)?;
        let (slots, names) = (area.slots.changed(), area.prune.changed());
        let mut items = vec![];
        for generation in &slots {
            let path = AreaPath::Slot(*generation);
            match area.slots.get(generation).copied() {
                Some(entry) if area.settled.get(&path) != Some(&entry.identity()) => {
                    items.push(slot_item(area, *generation, entry));
                }
                found => {
                    if found.is_none() {
                        area.settled.remove(&path);
                    }
                    area.slots.judged(generation);
                }
            }
        }
        for name in &names {
            let path = AreaPath::Prune(*name);
            match area.prune.get(name).copied() {
                Some(entry) if area.settled.get(&path) != Some(&entry.identity()) => {
                    items.push(AreaItem { entry: AreaEntry::Prune, binding: entry.binding() });
                }
                found => {
                    if found.is_none() {
                        area.settled.remove(&path);
                    }
                    area.prune.judged(name);
                }
            }
        }
        self.visits.set(self.visits.get() + (slots.len() + names.len()) as u64);
        Ok(items)
    }

    fn settle(&mut self, place: &Binding, item: &AreaItem) -> Result<()> {
        let identity = number_of(&item.binding)?;
        if let Some(path) = self.path_of(place, item)? {
            let area = self.area_of_mut(place)?;
            area.settled.insert(path, identity);
            match path {
                AreaPath::Slot(generation) => area.slots.judged(&generation),
                AreaPath::Prune(name) => area.prune.judged(&name),
            }
        }
        Ok(())
    }

    fn same_entry(&self, entry: &Binding, generation: &Binding) -> Result<bool> {
        Ok(number_of(entry)? == number_of(generation)?)
    }

    fn lock_prune(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>> {
        take_lock(&self.prune_locked, number_of(place)?, "prune of copy")
    }

    /// Memory sees every holder.
    fn holders(&mut self, generation: &Gen) -> Result<Holders> {
        let read = self.generation(&generation.binding)?;
        Ok(Holders { seen: read.holders.clone(), complete: !read.holders_hidden })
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
        area.prune.insert(name, moved);
        if moved == it {
            return Ok(Moved::Moved);
        }
        self.run_scheduled(During::MoveBack)?;
        let area = self.area_of_mut(place)?;
        let found = moved.binding();
        // The way back is an exclusive move too: whatever took the slot meanwhile stays, and the entry stays here.
        if area.slots.contains_key(&retired.slot) {
            return Ok(Moved::Mismatch { found, at: Some(format!("prune/{name:x}")) });
        }
        area.prune.remove(&name);
        area.slots.insert(retired.slot, moved);
        Ok(Moved::Mismatch { found, at: None })
    }

    fn fence(&mut self, _place: &Binding) -> Result<()> {
        self.run_scheduled(During::Fence)
    }

    /// Reads the generation as `capture` does, and lists each written file by its stamp. An ignored file that is not a
    /// cache's goes into the backup from the same read that admits it to the set, so a file saved in the set is one
    /// the backup holds, whether a process wrote it or the build carried it in. A write during the read leaves that
    /// file out of what is removed and out of what is saved.
    fn capture_for_prune(
        &mut self,
        trees: &mut dyn Trees,
        generation: &Gen,
        since: &TreeId,
        mode: Capture,
    ) -> Result<PruneCapture> {
        let started = i128::from(self.writes);
        let before: BTreeMap<String, Stat<String>> = {
            let read = self.generation(&generation.binding)?;
            read.files.keys().filter_map(|path| stat_of(read, path).map(|stat| (path.clone(), stat))).collect()
        };
        let tree = self.read_into(trees, &generation.binding, since, mode)?;
        self.run_scheduled(During::Read)?;
        let read = self.generation(&generation.binding)?;
        let mut set = CaptureSet::default();
        if !read.base_removed {
            set.entries.insert(BASE.into(), Captured::Saved { ctime: 0 });
        }
        let (mut backed_up, mut not_admitted) = (vec![], vec![]);
        for path in read.files.keys() {
            // A file made during the read was never read: it stays out of the set, so the walk leaves it.
            let (Some(after), Some(seen)) = (stat_of(read, path), before.get(path)) else { continue };
            // A cache is listed, never read: its stamp at the listing is what the walk checks.
            let captured = if self.is_cache(path) && trees.file(&read.base, path)?.is_none() {
                Captured::Saved { ctime: seen.ctime }
            } else if read.unreadable.contains(path) {
                Captured::Left(Left::Unreadable)
            } else {
                prune::admit(&Read { before: seen.clone(), opened: seen.clone(), after, started, granule: 0 })
            };
            match captured {
                Captured::Left(why) => {
                    set.left.push((path.clone(), why));
                    if why != Left::Unreadable {
                        not_admitted.push((path.clone(), trees.file(since, path)?));
                    }
                }
                Captured::Saved { .. } => {
                    if self.backs_up(trees, read, path)? {
                        backed_up.push((path.clone(), as_written(trees, &read.base, path, &read.files[path])?));
                    }
                }
            }
            set.entries.insert(path_key(path), captured);
        }
        // What a read that was not admitted saw may be torn: the change keeps what the last capture saved, as for a
        // file no read could open.
        let tree = if not_admitted.is_empty() { tree } else { trees.edit(&tree, &not_admitted)? };
        let ignored = if backed_up.is_empty() {
            None
        } else {
            let empty = trees.empty_tree()?;
            Some(trees.edit(&empty, &backed_up)?)
        };
        Ok(PruneCapture { tree, ignored, set })
    }

    fn remove_captured(
        &mut self,
        trees: &dyn Trees,
        generation: &Gen,
        committed: &PruneCapture,
    ) -> Result<Vec<(String, Left)>> {
        self.run_scheduled(During::Walk)?;
        let set = &committed.set;
        let read = self.generation(&generation.binding)?;
        let mut left = vec![];
        let mut removed = vec![];
        for (path, bytes) in &read.files {
            if bytes.is_none() {
                removed.push(path.clone());
                continue;
            }
            let ctime = i128::from(read.stamps.get(path).copied().unwrap_or(0));
            let met = Met { directory: false, same_mount: true, ctime };
            let held = self.held(trees, read, committed, path)?;
            match prune::may_remove(met, set.entries.get(path_key(path).as_ref()).copied(), held) {
                Ok(()) => removed.push(path.clone()),
                Err(why) => left.push((path.clone(), why)),
            }
        }
        // The base's files are the base tree's, which the store keeps.
        let base = Met { directory: true, same_mount: true, ctime: 0 };
        let base_removed = prune::may_remove(base, set.entries.get(BASE).copied(), Held::Saved).is_ok();
        let read = self.generation_mut(&generation.binding)?;
        for path in removed {
            read.files.remove(&path);
            read.stamps.remove(&path);
        }
        read.base_removed |= base_removed;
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
        self.forget_dirty(number_of(place)?, identity);
        Ok(RootRemoval::Removed)
    }

    fn forget_build(&mut self, place: &Binding, generation: &Gen) -> Result<()> {
        let identity = number_of(&generation.binding)?;
        let log = &mut self.area_of_mut(place)?.log;
        if log.get(&generation.id) == Some(&identity) {
            log.remove(&generation.id);
        }
        Ok(())
    }

    /// The bytes written over the base: the base itself is shared with the store. Memory files have one name each.
    fn size(&mut self, generation: &Gen) -> Result<Size> {
        let read = self.generation(&generation.binding)?;
        let n = read.files.values().flatten().map(|bytes| bytes.len() as u64).sum();
        Ok(Size { bytes: Bytes { n, how: Measure::Unshared }, shared_names: 0 })
    }
}

/// What a process wrote at `path`, as a tree holds it: a write keeps the kind the file had, as on a file system.
fn as_written(trees: &dyn Trees, base: &TreeId, path: &str, bytes: &Option<FileBytes>) -> Result<Option<File>> {
    let Some(bytes) = bytes else { return Ok(None) };
    let kind = trees.file(base, path)?.map_or(FileKind::Normal, |file| file.kind);
    Ok(Some(File { kind, bytes: bytes.clone() }))
}

/// A written file's key in a capture set. A memory file has one name for its life, so its path is its identity, and
/// its stamp, which every write changes, is its ctime.
fn path_key(path: &str) -> Box<[u8]> {
    let mut key = b"file:".to_vec();
    key.extend(path.as_bytes());
    key.into()
}

/// What a `stat` of a written file shows; a file carried into the generation at its build has stamp 0. `None` for a
/// path the generation deleted.
fn stat_of(generation: &Generation, path: &str) -> Option<Stat<String>> {
    let bytes = generation.files.get(path)?.as_ref()?;
    let stamp = i128::from(generation.stamps.get(path).copied().unwrap_or(0));
    Some(Stat { identity: path.to_string(), size: bytes.len() as u64, mtime: stamp, ctime: stamp })
}

fn take_lock(locked: &Rc<RefCell<BTreeSet<u64>>>, number: u64, what: &str) -> Result<Box<dyn CopyLock>> {
    if !locked.borrow_mut().insert(number) {
        return Err(Error::Unavailable(format!("{what} {number} is locked")));
    }
    Ok(Box::new(MemoryCopyLock { locked: locked.clone(), number }))
}

impl State {
    /// A generation's writes are saved: it is no longer listed as written.
    fn forget_dirty(&mut self, area: u64, identity: u64) {
        if let Some(dirty) = self.dirty.get_mut(&area) {
            dirty.remove(&identity);
            if dirty.is_empty() {
                self.dirty.remove(&area);
            }
        }
    }

    /// What a generation holds, as a tree: its tracked files and its untracked files that are not ignored. An ignore
    /// rule never hides a tracked file, as in git. Once a prune may have removed files, what is absent keeps its bytes
    /// in `since`, so the read starts from `since` and applies only what is there.
    fn read_into(&self, trees: &mut dyn Trees, entry: &Binding, since: &TreeId, mode: Capture) -> Result<TreeId> {
        let read = self.generation(entry)?;
        let mut edits: Vec<(String, Option<File>)> = vec![];
        for (path, bytes) in &read.files {
            self.reads.set(self.reads.get() + 1);
            if self.is_ignored(path) && trees.file(&read.base, path)?.is_none() {
                continue;
            }
            if mode == Capture::AfterRemovalBegan && bytes.is_none() {
                continue;
            }
            // No read opens it, so it stays as the last capture saved it.
            if read.unreadable.contains(path) {
                edits.push((path.clone(), trees.file(since, path)?));
                continue;
            }
            edits.push((path.clone(), as_written(trees, &read.base, path, bytes)?));
        }
        let from = if mode == Capture::AfterRemovalBegan { since } else { &read.base };
        trees.edit(from, &edits)
    }

    /// Whether a file's bytes go into the prune's backup: it is ignored, not a cache's, and its base does not track it.
    fn backs_up(&self, trees: &dyn Trees, read: &Generation, path: &str) -> Result<bool> {
        Ok(self.is_ignored(path) && !self.is_cache(path) && trees.file(&read.base, path)?.is_none())
    }

    /// What keeps a written file's bytes once the walk removes it: the committed change or backup, holding exactly the
    /// bytes it has now at its path, or else a declared cache it is under and its base does not track. Every write
    /// moves a memory file's stamp, so while the stamp is the one the read admitted, these are the bytes it read.
    fn held(&self, trees: &dyn Trees, read: &Generation, committed: &PruneCapture, path: &str) -> Result<Held> {
        let written = as_written(trees, &read.base, path, &read.files[path])?;
        for tree in std::iter::once(&committed.tree).chain(&committed.ignored) {
            if written.is_some() && trees.file(tree, path)? == written {
                return Ok(Held::Saved);
            }
        }
        if self.is_cache(path) && trees.file(&read.base, path)?.is_none() {
            return Ok(Held::Cache);
        }
        Ok(Held::Nowhere)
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

/// A slot's entry as a sweep sees it, with what the build log says of it.
fn slot_item(area: &Area, generation: GenId, entry: Entry) -> AreaItem {
    let logged = match (area.log.get(&generation), entry) {
        (None, _) => Logged::No,
        (Some(identity), Entry::Generation(at)) if *identity == at => Logged::SameIdentity,
        (Some(_), _) => Logged::OtherIdentity,
    };
    AreaItem { entry: AreaEntry::Slot { generation, logged }, binding: entry.binding() }
}
