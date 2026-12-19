//! The memory backend's state, and what the outside world can do to it (see `Outside`): write into a generation through its name or
//! through a held directory, take a copy's name, plant an entry in loom's area, hold a generation, and reboot.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use super::trees::tree_of;
use crate::lanes::backend::{Epoch, HeldBy, Holder};
use crate::lanes::decide::area::AreaEntry;
use crate::lanes::history::{FileBytes, Trees};
use crate::lanes::ids::{BootId, GenId, TreeId};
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
    pub slots: BTreeMap<GenId, Entry>,
    pub reclaim: BTreeMap<GenId, Entry>,
    /// The build log: each build's number and the identity it was made with.
    pub log: BTreeMap<GenId, u64>,
    /// What a sweep judged at each path, by identity.
    pub settled: BTreeMap<AreaPath, u64>,
}

/// A path in a copy's area.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum AreaPath {
    Slot(GenId),
    Reclaim(GenId),
}

impl AreaPath {
    pub(super) fn of(entry: AreaEntry) -> Option<Self> {
        match entry {
            AreaEntry::Slot { generation, .. } => Some(AreaPath::Slot(generation)),
            AreaEntry::Reclaim(generation) => Some(AreaPath::Reclaim(generation)),
            AreaEntry::Own | AreaEntry::Unknown => None,
        }
    }
}

/// A generation, or an entry loom did not make: a base tree that is never enumerated, and what was written over it.
pub(super) struct Generation {
    pub base: TreeId,
    /// Paths written (`Some`) or deleted (`None`) since the generation was built.
    pub files: BTreeMap<String, Option<FileBytes>>,
    pub holders: Vec<Holder>,
    /// The number loom built it under; `None` for an entry another process made.
    pub id: Option<GenId>,
    /// Counts writes; `captured` is the count a saved capture held.
    pub epoch: Epoch,
    pub captured: Epoch,
    /// While a reclaim excludes writers: whether one wrote anyway, which breaks the exclusion as a write breaks a
    /// lease.
    pub excluded: Option<bool>,
}

/// A backend step another process acts during, in tests that put a write between two of reclaim's steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum During {
    Prove,
    Unlink,
}

/// A write another process makes during a backend step.
pub(super) struct Scheduled {
    pub during: During,
    pub generation: Binding,
    pub path: String,
    pub bytes: Option<FileBytes>,
}

/// Generations in memory, and every copy's area.
pub(super) struct State {
    pub(super) boot: BootId,
    pub(super) areas: BTreeMap<u64, Area>,
    pub(super) generations: BTreeMap<u64, Generation>,
    pub(super) next_identity: u64,
    pub(super) ignored: Vec<String>,
    pub(super) caches: Vec<String>,
    pub(super) locked: Rc<RefCell<BTreeSet<u64>>>,
    pub(super) scheduled: Vec<Scheduled>,
}

impl State {
    pub fn new(boot: BootId) -> Self {
        Self {
            boot,
            areas: BTreeMap::new(),
            generations: BTreeMap::new(),
            next_identity: 1,
            ignored: vec![],
            caches: vec![],
            locked: Rc::default(),
            scheduled: vec![],
        }
    }

    /// Paths under `prefix` are ignored: carried to new generations, never put in the change's tree.
    pub fn ignore(&mut self, prefix: &str) {
        self.ignored.push(prefix.into());
    }

    /// Paths under `prefix` are a declared cache: ignored, and freed from retired generations at once.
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
        match self.at_name(place)? {
            Some(at) => self.read(trees, &at, path),
            None => Ok(None),
        }
    }

    /// What a reader holding `generation` sees at `path`, wherever the generation now is.
    pub fn read(&self, trees: &dyn Trees, generation: &Binding, path: &str) -> Result<Option<FileBytes>> {
        let generation = self.generation(generation)?;
        match generation.files.get(path) {
            Some(written) => Ok(written.clone()),
            None => trees.file(&generation.base, path),
        }
    }

    /// A writer writing into whatever is at the copy's name.
    pub fn write_at_name(&mut self, place: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        let at = self.at_name(place)?.ok_or_else(|| Error::NotFound("no generation at the name".into()))?;
        self.write(&at, path, bytes)
    }

    /// A writer writing into a generation it holds, wherever that generation now is.
    pub fn write(&mut self, generation: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        let generation = self.generation_mut(generation)?;
        generation.files.insert(path.into(), bytes.map(Into::into));
        generation.epoch.0 += 1;
        if let Some(broken) = &mut generation.excluded {
            *broken = true;
        }
        Ok(())
    }

    /// A writer that writes into `generation` when loom next runs the step `during`.
    pub fn write_during(&mut self, during: During, generation: &Binding, path: &str, bytes: Option<&[u8]>) {
        let (generation, path, bytes) = (generation.clone(), path.into(), bytes.map(Into::into));
        self.scheduled.push(Scheduled { during, generation, path, bytes });
    }

    /// Makes the writes scheduled for the step `during`.
    pub(super) fn run_scheduled(&mut self, during: During) -> Result<()> {
        let (now, later) = std::mem::take(&mut self.scheduled).into_iter().partition(|s| s.during == during);
        self.scheduled = later;
        for write in now {
            self.write(&write.generation, &write.path, write.bytes.as_deref())?;
        }
        Ok(())
    }

    /// Another process moves the copy away and puts its own entry, holding `files`, at the name.
    pub fn take_name(&mut self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        let identity = self.foreign_entry(files);
        self.area_of_mut(place)?.name = Some(Entry::Foreign(identity));
        Ok(())
    }

    /// Another process makes an entry holding `files` at a slot path, such as one it held before the slot was
    /// reclaimed. Nothing happens if the path is taken.
    pub fn plant_slot(&mut self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        let identity = self.foreign_entry(files);
        self.area_of_mut(place)?.slots.entry(generation).or_insert(Entry::Foreign(identity));
        Ok(())
    }

    /// Another process makes an entry holding `files` at a generation's reclaim path. Nothing happens if it is taken.
    pub fn plant_reclaim(&mut self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        let identity = self.foreign_entry(files);
        self.area_of_mut(place)?.reclaim.entry(generation).or_insert(Entry::Foreign(identity));
        Ok(())
    }

    /// Another process moves whatever is at a slot path away and puts its own entry, holding `files`, there.
    pub fn replace_slot(&mut self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        let identity = self.foreign_entry(files);
        self.area_of_mut(place)?.slots.insert(generation, Entry::Foreign(identity));
        Ok(())
    }

    fn foreign_entry(&mut self, files: &[(&str, &[u8])]) -> u64 {
        let identity = self.new_identity();
        let files = files.iter().map(|(path, bytes)| (path.to_string(), Some(FileBytes::from(*bytes)))).collect();
        self.generations.insert(
            identity,
            Generation {
                base: tree_of(None),
                files,
                holders: vec![],
                id: None,
                epoch: Epoch(0),
                captured: Epoch(0),
                excluded: None,
            },
        );
        identity
    }

    pub fn hold(&mut self, generation: &Binding, how: HeldBy) -> Result<()> {
        let holder = Holder { pid: 1, command: "writer".into(), how };
        self.generation_mut(generation)?.holders.push(holder);
        Ok(())
    }

    pub fn release(&mut self, generation: &Binding) -> Result<()> {
        self.generation_mut(generation)?.holders.clear();
        Ok(())
    }

    /// A reboot: every process ends, so only mounts still hold generations.
    pub fn reboot(&mut self, boot: BootId) {
        self.boot = boot;
        for generation in self.generations.values_mut() {
            generation.holders.retain(|h| h.how == HeldBy::Mount);
        }
    }

    pub(super) fn new_identity(&mut self) -> u64 {
        let identity = self.next_identity;
        self.next_identity += 1;
        identity
    }

    pub(super) fn area_of(&self, place: &Binding) -> Result<&Area> {
        self.areas.get(&number_of(place)?).ok_or_else(|| Error::NotFound(format!("area of {place:?}")))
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
