//! The memory backend's state, and what the outside world can do to it (see `Outside`): write into a generation through
//! its name or through a held directory, take a copy's name, plant an entry in loom's area, move a generation away,
//! and hold one.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::trees::tree_of;
use crate::lanes::backend::{Epoch, HeldBy, Holder};
use crate::lanes::decide::prune::Aside;
use crate::lanes::history::{ContentId, File, FileBytes, Trees};
use crate::lanes::ids::{GenId, TreeId};
use crate::lanes::lane::{BackendKind, Binding};
use crate::{Error, Result};

/// The memory backend's format version in bindings.
const BINDING_VERSION: u16 = 1;

/// What occupies a place: one of loom's generations by identity, or something loom did not make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Entry {
    Generation(u64),
    Foreign(u64),
}

impl Entry {
    pub(super) fn binding(self) -> Binding {
        binding(self.identity())
    }

    pub(super) fn identity(self) -> u64 {
        match self {
            Entry::Generation(identity) | Entry::Foreign(identity) => identity,
        }
    }
}

#[derive(Default)]
pub(super) struct Area {
    pub name: Option<Entry>,
    pub slots: Paths<GenId>,
    /// The prune area, by the fresh name each move takes.
    pub prune: Paths<u64>,
    /// The build log: each build's number and the identity it was made with.
    pub log: BTreeMap<GenId, u64>,
    /// The build log by identity.
    pub built: BTreeMap<u64, GenId>,
    /// What a sweep judged at each path, by identity.
    pub settled: BTreeMap<AreaPath, u64>,
    /// The files prunes set aside, by name.
    pub set_aside: BTreeMap<String, SetAside>,
}

/// A file a prune set aside: the path it had in its generation, its bytes, and what the set-aside record says of it.
pub(super) struct SetAside {
    pub path: String,
    pub file: File,
    pub recorded: Option<Aside<ContentId>>,
}

/// Entries by path, with the paths whose entry was made, replaced or removed and not judged since: what a sweep reads,
/// so it costs what changed, as a directory backend's events make it.
pub(super) struct Paths<K> {
    entries: BTreeMap<K, Entry>,
    changed: BTreeSet<K>,
}

impl<K> Default for Paths<K> {
    fn default() -> Self {
        Self { entries: BTreeMap::new(), changed: BTreeSet::new() }
    }
}

impl<K: Ord + Copy> Paths<K> {
    pub fn get(&self, key: &K) -> Option<&Entry> {
        self.entries.get(key)
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    pub fn insert(&mut self, key: K, entry: Entry) -> Option<Entry> {
        self.changed.insert(key);
        self.entries.insert(key, entry)
    }

    pub fn insert_if_vacant(&mut self, key: K, entry: Entry) {
        if !self.contains_key(&key) {
            self.insert(key, entry);
        }
    }

    pub fn remove(&mut self, key: &K) -> Option<Entry> {
        let removed = self.entries.remove(key);
        if removed.is_some() {
            self.changed.insert(*key);
        }
        removed
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut Entry> {
        if self.contains_key(key) {
            self.changed.insert(*key);
        }
        self.entries.get_mut(key)
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&Entry) -> bool) {
        let gone: Vec<K> = self.entries.iter().filter(|(_, entry)| !keep(entry)).map(|(key, _)| *key).collect();
        for key in gone {
            self.remove(&key);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &Entry)> {
        self.entries.iter()
    }

    pub fn values(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn changed(&self) -> Vec<K> {
        self.changed.iter().copied().collect()
    }

    /// A sweep judged the path as it is now.
    pub fn judged(&mut self, key: &K) {
        self.changed.remove(key);
    }
}

/// A path in a copy's area: a slot, or a name in the prune area.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum AreaPath {
    Slot(GenId),
    Prune(u64),
}

/// A generation, or an entry loom did not make: a base tree that is never enumerated, and what was written over it.
pub(super) struct Generation {
    pub base: TreeId,
    /// Paths written (`Some`) or deleted (`None`) since the generation was built.
    pub files: BTreeMap<String, Option<FileBytes>>,
    /// Each written path's stamp: a count no other write ever had, so it is the file's identity and ctime at once.
    pub stamps: BTreeMap<String, u64>,
    /// Paths no read can open.
    pub unreadable: BTreeSet<String>,
    /// Whether a prune removed the files of the base. Their bytes are in the store, so a capture saved them.
    pub base_removed: bool,
    pub holders: Vec<Holder>,
    /// Some processes using it cannot be inspected, so a view of its holders is incomplete.
    pub holders_hidden: bool,
    /// The area of the copy that built it; `None` for an entry loom did not make.
    pub area: Option<u64>,
    /// Counts writes; `captured` is the count a saved capture held.
    pub epoch: Epoch,
    pub captured: Epoch,
}

impl Generation {
    pub(super) fn new(base: TreeId, files: BTreeMap<String, Option<FileBytes>>) -> Self {
        Self {
            base,
            files,
            stamps: BTreeMap::new(),
            unreadable: BTreeSet::new(),
            base_removed: false,
            holders: vec![],
            holders_hidden: false,
            area: None,
            epoch: Epoch(0),
            captured: Epoch(0),
        }
    }

    /// Whether a prune left nothing in it.
    pub(super) fn is_empty(&self) -> bool {
        self.base_removed && self.files.values().all(Option::is_none)
    }
}

/// A backend step another process acts during, in tests that put an act between two of loom's steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum During {
    /// A build's number is allocated, and its slot not yet checked.
    Allocate,
    /// A build is in its slot, and not yet returned.
    Occupy,
    /// A capture is saved, and not yet acknowledged to the backend.
    Captured,
    Locate,
    Move,
    /// An entry that is not the generation was moved out of the slot, and is not yet moved back.
    MoveBack,
    Fence,
    Read,
    Walk,
    RemoveRoot,
}

/// What another process does during a backend step.
#[derive(Clone, Debug)]
pub enum Act {
    Write {
        generation: Binding,
        path: String,
        bytes: Option<FileBytes>,
    },
    ReplaceSlot {
        place: Binding,
        generation: GenId,
        files: Vec<(String, FileBytes)>,
    },
    MoveAway {
        place: Binding,
        generation: Binding,
    },
    PlantPrune {
        place: Binding,
        files: Vec<(String, FileBytes)>,
    },
    /// Makes an entry in the slot of the build being made, during `Allocate`.
    PlantBuilding {
        place: Binding,
        files: Vec<(String, FileBytes)>,
    },
    /// Moves the build just made out of its slot and makes an entry there, during `Occupy`.
    ReplaceBuilding {
        place: Binding,
        files: Vec<(String, FileBytes)>,
    },
    TakeName {
        place: Binding,
        files: Vec<(String, FileBytes)>,
    },
    /// Loom's process stops here: the call fails, and the run ends with it.
    Stop,
}

pub(super) struct Scheduled {
    pub during: During,
    /// Occurrences of the step to let pass first.
    pub skip: u32,
    pub act: Act,
}

/// What a copy's area holds, as a process that lists it sees it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AreaView {
    pub name: Option<Binding>,
    pub slots: BTreeMap<GenId, Binding>,
    /// Each build loom made, by number, wherever it is now.
    pub built: BTreeMap<GenId, Binding>,
}

/// Generations in memory, and every copy's area.
pub(super) struct State {
    pub(super) areas: BTreeMap<u64, Area>,
    pub(super) generations: BTreeMap<u64, Generation>,
    pub(super) next_identity: u64,
    pub(super) ignored: Vec<String>,
    pub(super) caches: Vec<String>,
    pub(super) locked: Rc<RefCell<BTreeSet<u64>>>,
    pub(super) prune_locked: Rc<RefCell<BTreeSet<u64>>>,
    /// Counts writes, for stamps.
    pub(super) writes: u64,
    pub(super) scheduled: Vec<Scheduled>,
    /// Generations written since their last saved capture, by identity, under the area of the copy that built them.
    pub(super) dirty: BTreeMap<u64, BTreeSet<u64>>,
    /// Entries and generations the backend looked at to list an area, what changed in it, or what was written: the
    /// work a sweep costs, counted.
    pub(super) visits: Cell<u64>,
}

impl State {
    pub fn new() -> Self {
        Self {
            areas: BTreeMap::new(),
            generations: BTreeMap::new(),
            next_identity: 1,
            ignored: vec![],
            caches: vec![],
            locked: Rc::default(),
            prune_locked: Rc::default(),
            writes: 0,
            scheduled: vec![],
            dirty: BTreeMap::new(),
            visits: Cell::new(0),
        }
    }

    /// Paths under `prefix` are ignored: carried to new generations, never put in the change's tree.
    pub fn ignore(&mut self, prefix: &str) {
        self.ignored.push(prefix.into());
    }

    /// Paths under `prefix` are a declared cache: ignored, and listed but never read by a prune.
    pub fn cache(&mut self, prefix: &str) {
        self.caches.push(prefix.into());
    }

    /// The generation at a copy's name, as a binding, if one of loom's is there.
    pub fn at_name(&self, place: &Binding) -> Result<Option<Binding>> {
        Ok(match self.area_of(place)?.name {
            Some(Entry::Generation(identity)) => Some(binding(identity)),
            _ => None,
        })
    }

    /// What a reader of the copy's name sees at `path`.
    pub fn read_at_name(&self, trees: &dyn Trees, place: &Binding, path: &str) -> Result<Option<FileBytes>> {
        match self.area_of(place)?.name {
            Some(entry) => self.read(trees, &entry.binding(), path),
            None => Ok(None),
        }
    }

    /// What a reader holding `generation` sees at `path`, wherever the generation now is.
    pub fn read(&self, trees: &dyn Trees, generation: &Binding, path: &str) -> Result<Option<FileBytes>> {
        let generation = self.generation(generation)?;
        match generation.files.get(path) {
            Some(written) => Ok(written.clone()),
            None if generation.base_removed => Ok(None),
            None => Ok(trees.file(&generation.base, path)?.map(|file| file.bytes)),
        }
    }

    /// A writer writing into whatever is at the copy's name.
    pub fn write_at_name(&mut self, place: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        let at = self.at_name(place)?.ok_or_else(|| Error::NotFound("no generation at the name".into()))?;
        self.write(&at, path, bytes)
    }

    /// A writer writing into a generation it holds, wherever that generation now is.
    pub fn write(&mut self, generation: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        self.writes += 1;
        let stamp = self.writes;
        let identity = number_of(generation)?;
        if let Some(area) = self.generation(generation)?.area {
            self.dirty.entry(area).or_default().insert(identity);
        }
        let generation = self.generation_mut(generation)?;
        generation.files.insert(path.into(), bytes.map(Into::into));
        generation.stamps.insert(path.into(), stamp);
        generation.epoch.0 += 1;
        Ok(())
    }

    /// A process that held a file open since before a prune set it aside writes into it: the file a prune set aside from
    /// `path` of a generation of this copy.
    pub fn write_set_aside(&mut self, place: &Binding, path: &str, bytes: &[u8]) -> Result<()> {
        let area = self.area_of_mut(place)?;
        let aside = area.set_aside.values_mut().find(|aside| aside.path == path);
        let aside = aside.ok_or_else(|| Error::NotFound(format!("nothing set aside from {path}")))?;
        aside.file.bytes = bytes.into();
        Ok(())
    }

    /// The paths of what the copy's prunes set aside and no run freed yet.
    pub fn set_aside_paths(&self, place: &Binding) -> Result<Vec<String>> {
        Ok(self.area_of(place)?.set_aside.values().map(|aside| aside.path.clone()).collect())
    }

    /// A writer that writes into `generation` when loom next runs the step `during`.
    pub fn write_during(&mut self, during: During, generation: &Binding, path: &str, bytes: Option<&[u8]>) {
        let (generation, path, bytes) = (generation.clone(), path.into(), bytes.map(Into::into));
        self.during(during, 0, Act::Write { generation, path, bytes });
    }

    /// Another process does `act` when loom runs the step `during`, after letting `skip` runs of it pass.
    pub fn during(&mut self, during: During, skip: u32, act: Act) {
        self.scheduled.push(Scheduled { during, skip, act });
    }

    /// Does what was scheduled for the step `during`.
    pub(super) fn run_scheduled(&mut self, during: During) -> Result<()> {
        self.run_scheduled_on(during, None)
    }

    /// Does what was scheduled for the step `during`, which acts on the build `building`, if any.
    pub(super) fn run_scheduled_on(&mut self, during: During, building: Option<GenId>) -> Result<()> {
        let mut now = vec![];
        for mut scheduled in std::mem::take(&mut self.scheduled) {
            if scheduled.during == during && scheduled.skip == 0 {
                now.push(scheduled.act);
                continue;
            }
            if scheduled.during == during {
                scheduled.skip -= 1;
            }
            self.scheduled.push(scheduled);
        }
        let building = || building.ok_or_else(|| Error::Refused("no build is being made".into()));
        for act in now {
            match act {
                Act::PlantBuilding { place, files } => {
                    let identity = self.foreign_entry_owned(files);
                    self.area_of_mut(&place)?.slots.insert_if_vacant(building()?, Entry::Foreign(identity));
                }
                Act::ReplaceBuilding { place, files } => {
                    let identity = self.foreign_entry_owned(files);
                    self.area_of_mut(&place)?.slots.insert(building()?, Entry::Foreign(identity));
                }
                Act::Stop => return Err(Error::Unavailable("the process stopped".into())),
                Act::TakeName { place, files } => {
                    let identity = self.foreign_entry_owned(files);
                    self.area_of_mut(&place)?.name = Some(Entry::Foreign(identity));
                }
                Act::Write { generation, path, bytes } => self.write(&generation, &path, bytes.as_deref())?,
                Act::ReplaceSlot { place, generation, files: f } => {
                    let identity = self.foreign_entry_owned(f);
                    self.area_of_mut(&place)?.slots.insert(generation, Entry::Foreign(identity));
                }
                Act::MoveAway { place, generation } => _ = self.move_away(&place, &generation)?,
                Act::PlantPrune { place, files: f } => {
                    let identity = self.foreign_entry_owned(f);
                    let name = self.new_identity();
                    self.area_of_mut(&place)?.prune.insert(name, Entry::Foreign(identity));
                }
            }
        }
        Ok(())
    }

    /// What a copy's area holds now.
    pub fn area_view(&self, place: &Binding) -> Result<AreaView> {
        // A copy's area is made when it is first locked; until then it holds nothing.
        let Some(area) = self.areas.get(&number_of(place)?) else { return Ok(AreaView::default()) };
        Ok(AreaView {
            name: area.name.map(Entry::binding),
            slots: area.slots.iter().map(|(generation, entry)| (*generation, entry.binding())).collect(),
            built: area.log.iter().map(|(generation, identity)| (*generation, binding(*identity))).collect(),
        })
    }

    /// Another process moves the copy away and puts its own entry, holding `files`, at the name.
    pub fn take_name(&mut self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        let identity = self.foreign_entry(files);
        self.area_of_mut(place)?.name = Some(Entry::Foreign(identity));
        Ok(())
    }

    /// Another process makes an entry holding `files` at a slot path, such as one it held before the slot was
    /// pruned. Nothing happens if the path is taken.
    pub fn plant_slot(&mut self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        let identity = self.foreign_entry(files);
        self.area_of_mut(place)?.slots.insert_if_vacant(generation, Entry::Foreign(identity));
        Ok(())
    }

    /// Another process makes an entry holding `files` at the top of the copy's prune area.
    pub fn plant_prune(&mut self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        let identity = self.foreign_entry(files);
        let name = self.new_identity();
        self.area_of_mut(place)?.prune.insert(name, Entry::Foreign(identity));
        Ok(())
    }

    /// Another process moves a generation out of the copy's area, from its slot or the prune area, to a place of its
    /// own. Returns whether it found it.
    pub fn move_away(&mut self, place: &Binding, generation: &Binding) -> Result<bool> {
        let identity = number_of(generation)?;
        let area = self.area_of_mut(place)?;
        let at = |entry: &Entry| *entry == Entry::Generation(identity);
        let before = area.slots.len() + area.prune.len();
        area.slots.retain(|entry| !at(entry));
        area.prune.retain(|entry| !at(entry));
        Ok(area.slots.len() + area.prune.len() < before)
    }

    /// Another process moves a generation it holds into a slot path. Nothing happens if the path is taken.
    pub fn put_in_slot(&mut self, place: &Binding, slot: GenId, generation: &Binding) -> Result<()> {
        let identity = number_of(generation)?;
        self.area_of_mut(place)?.slots.insert_if_vacant(slot, Entry::Generation(identity));
        Ok(())
    }

    /// Another process exchanges what is at the copy's name with what is in a slot, as a second publisher of the copy
    /// would. Nothing happens unless both places hold an entry.
    pub fn exchange(&mut self, place: &Binding, generation: GenId) -> Result<()> {
        let area = self.area_of_mut(place)?;
        if let (Some(name), Some(slot)) = (area.name.as_mut(), area.slots.get_mut(&generation)) {
            std::mem::swap(name, slot);
        }
        Ok(())
    }

    /// No read of `path` in `generation` can open it from now on.
    pub fn make_unreadable(&mut self, generation: &Binding, path: &str) -> Result<()> {
        self.generation_mut(generation)?.unreadable.insert(path.into());
        Ok(())
    }

    /// Another process moves whatever is at a slot path away and puts its own entry, holding `files`, there.
    pub fn replace_slot(&mut self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        let identity = self.foreign_entry(files);
        self.area_of_mut(place)?.slots.insert(generation, Entry::Foreign(identity));
        Ok(())
    }

    fn foreign_entry(&mut self, files: &[(&str, &[u8])]) -> u64 {
        self.foreign_entry_owned(
            files.iter().map(|(path, bytes)| (path.to_string(), FileBytes::from(*bytes))).collect(),
        )
    }

    fn foreign_entry_owned(&mut self, files: Vec<(String, FileBytes)>) -> u64 {
        let identity = self.new_identity();
        let files = files.into_iter().map(|(path, bytes)| (path, Some(bytes))).collect();
        self.generations.insert(identity, Generation::new(tree_of(None), files));
        identity
    }

    pub fn hold(&mut self, generation: &Binding, how: HeldBy) -> Result<()> {
        let holder = Holder { pid: 1, command: "writer".into(), how };
        self.generation_mut(generation)?.holders.push(holder);
        Ok(())
    }

    /// From now on a look at the generation's holders cannot inspect every process.
    pub fn hide_holders(&mut self, generation: &Binding) -> Result<()> {
        self.generation_mut(generation)?.holders_hidden = true;
        Ok(())
    }

    pub fn release(&mut self, generation: &Binding) -> Result<()> {
        self.generation_mut(generation)?.holders.clear();
        Ok(())
    }

    pub(super) fn new_identity(&mut self) -> u64 {
        let identity = self.next_identity;
        self.next_identity += 1;
        identity
    }

    pub(super) fn area_of(&self, place: &Binding) -> Result<&Area> {
        self.areas.get(&number_of(place)?).ok_or_else(|| Error::NotFound(format!("area of {place:?}")))
    }

    /// The name the generation has in the prune area of `place`, while it is there.
    pub(super) fn prune_name(&self, place: &Binding, generation: &Binding) -> Result<Option<u64>> {
        let it = Entry::Generation(number_of(generation)?);
        Ok(self.area_of(place)?.prune.iter().find(|(_, entry)| **entry == it).map(|(name, _)| *name))
    }

    pub(super) fn area_of_mut(&mut self, place: &Binding) -> Result<&mut Area> {
        self.areas.get_mut(&number_of(place)?).ok_or_else(|| Error::NotFound(format!("area of {place:?}")))
    }

    pub(super) fn generation(&self, generation: &Binding) -> Result<&Generation> {
        let identity = number_of(generation)?;
        self.generations.get(&identity).ok_or_else(|| Error::NotFound(format!("generation {identity}")))
    }

    pub(super) fn generation_mut(&mut self, generation: &Binding) -> Result<&mut Generation> {
        let identity = number_of(generation)?;
        self.generations.get_mut(&identity).ok_or_else(|| Error::NotFound(format!("generation {identity}")))
    }

    /// Whether a path is ignored or a declared cache, and so not part of the change's tree unless it is tracked.
    pub(super) fn is_ignored(&self, path: &str) -> bool {
        self.ignored.iter().chain(&self.caches).any(|prefix| path.starts_with(prefix.as_str()))
    }

    pub(super) fn is_cache(&self, path: &str) -> bool {
        self.caches.iter().any(|prefix| path.starts_with(prefix.as_str()))
    }
}

pub(super) fn binding(number: u64) -> Binding {
    Binding { backend: BackendKind::Memory, version: BINDING_VERSION, bytes: number.to_be_bytes().into() }
}

pub(super) fn number_of(binding: &Binding) -> Result<u64> {
    let bytes: [u8; 8] = match (binding.backend, binding.version) {
        (BackendKind::Memory, BINDING_VERSION) => binding.bytes.as_ref().try_into().ok(),
        _ => None,
    }
    .ok_or_else(|| Error::Refused(format!("{binding:?} is not a memory binding")))?;
    Ok(u64::from_be_bytes(bytes))
}
