//! The memory backend as loom uses it, and the outside world acting on the same state while loom runs: writers,
//! processes that take a copy's name, plant entries in its area or move a generation away, and holders.

use std::cell::RefCell;
use std::rc::Rc;

use super::world::{Act, AreaView, During, State};
use crate::Result;
use crate::lanes::backend::{
    AreaItem, Capture, CopyBackend, CopyLock, Epoch, FreedAside, HeldBy, Holders, Located, Moved, PruneCapture,
    PruneRoot, RootRemoval, SavedAside, Size,
};
use crate::lanes::decide::Found;
use crate::lanes::decide::locality::Reach;
use crate::lanes::decide::prune::Left;
use crate::lanes::decide::recovery::Evidence;
use crate::lanes::history::{FileBytes, Trees};
use crate::lanes::ids::{CopyId, GenId, TreeId};
use crate::lanes::lane::{Binding, Gen, Pending, Retired};

/// Generations in memory over base trees that are never enumerated, published by swapping entries between places.
pub struct MemoryBackend {
    state: Rc<RefCell<State>>,
}

impl MemoryBackend {
    pub fn new() -> Self {
        Self { state: Rc::new(RefCell::new(State::new())) }
    }

    /// Paths under `prefix` are ignored: carried to new generations, never put in the change's tree.
    pub fn ignore(&mut self, prefix: &str) {
        self.state.borrow_mut().ignore(prefix);
    }

    /// Paths under `prefix` are a declared cache: ignored, and listed but never read by a prune.
    pub fn cache(&mut self, prefix: &str) {
        self.state.borrow_mut().cache(prefix);
    }

    /// The world outside loom, acting on this backend's state.
    pub fn outside(&self) -> Outside {
        Outside { state: self.state.clone() }
    }

    /// Entries and generations looked at so far to list areas, what changed in them, and what was written.
    pub fn visits(&self) -> u64 {
        self.state.borrow().visits.get()
    }
}

/// Other processes and readers. They act between any two of loom's steps.
#[derive(Clone)]
pub struct Outside {
    state: Rc<RefCell<State>>,
}

impl Outside {
    /// The generation at a copy's name, if one of loom's is there.
    pub fn at_name(&self, place: &Binding) -> Result<Option<Binding>> {
        self.state.borrow().at_name(place)
    }

    /// What a reader of the copy's name sees at `path`.
    pub fn read_at_name(&self, trees: &dyn Trees, place: &Binding, path: &str) -> Result<Option<FileBytes>> {
        self.state.borrow().read_at_name(trees, place, path)
    }

    /// What a reader holding `generation` sees at `path`, wherever the generation now is.
    pub fn read(&self, trees: &dyn Trees, generation: &Binding, path: &str) -> Result<Option<FileBytes>> {
        self.state.borrow().read(trees, generation, path)
    }

    /// A writer writing into whatever is at the copy's name.
    pub fn write_at_name(&self, place: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        self.state.borrow_mut().write_at_name(place, path, bytes)
    }

    /// A writer writing into a generation it holds, wherever that generation now is.
    pub fn write(&self, generation: &Binding, path: &str, bytes: Option<&[u8]>) -> Result<()> {
        self.state.borrow_mut().write(generation, path, bytes)
    }

    /// A process that held a file open since before a prune set it aside writes into it.
    pub fn write_set_aside(&self, place: &Binding, path: &str, bytes: &[u8]) -> Result<()> {
        self.state.borrow_mut().write_set_aside(place, path, bytes)
    }

    /// The paths of what the copy's prunes set aside and no run freed yet.
    pub fn set_aside_paths(&self, place: &Binding) -> Result<Vec<String>> {
        self.state.borrow().set_aside_paths(place)
    }

    /// Another process moves the copy away and puts its own entry, holding `files`, at the name.
    pub fn take_name(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        self.state.borrow_mut().take_name(place, files)
    }

    /// Another process makes an entry holding `files` at a slot path. Nothing happens if the path is taken.
    pub fn plant_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        self.state.borrow_mut().plant_slot(place, generation, files)
    }

    /// Another process makes an entry holding `files` at the top of the copy's prune area.
    pub fn plant_prune(&self, place: &Binding, files: &[(&str, &[u8])]) -> Result<()> {
        self.state.borrow_mut().plant_prune(place, files)
    }

    /// Another process moves a generation out of the copy's area. Returns whether it found it there.
    pub fn move_away(&self, place: &Binding, generation: &Binding) -> Result<bool> {
        self.state.borrow_mut().move_away(place, generation)
    }

    /// Another process moves a generation it holds into a slot path, never over anything.
    pub fn put_in_slot(&self, place: &Binding, slot: GenId, generation: &Binding) -> Result<()> {
        self.state.borrow_mut().put_in_slot(place, slot, generation)
    }

    /// Another process exchanges what is at the copy's name with what is in a slot, as a second publisher would.
    pub fn exchange(&self, place: &Binding, generation: GenId) -> Result<()> {
        self.state.borrow_mut().exchange(place, generation)
    }

    /// No read of `path` in `generation` can open it from now on.
    pub fn make_unreadable(&self, generation: &Binding, path: &str) -> Result<()> {
        self.state.borrow_mut().make_unreadable(generation, path)
    }

    /// Another process moves whatever is at a slot path away and puts its own entry, holding `files`, there.
    pub fn replace_slot(&self, place: &Binding, generation: GenId, files: &[(&str, &[u8])]) -> Result<()> {
        self.state.borrow_mut().replace_slot(place, generation, files)
    }

    /// A writer that writes into `generation` when loom next runs the step `during`.
    pub fn write_during(&self, during: During, generation: &Binding, path: &str, bytes: Option<&[u8]>) {
        self.state.borrow_mut().write_during(during, generation, path, bytes);
    }

    /// Another process does `act` when loom next runs the step `during`.
    pub fn during(&self, during: During, act: Act) {
        self.state.borrow_mut().during(during, 0, act);
    }

    /// Another process does `act` when loom runs the step `during`, after letting `skip` runs of it pass.
    pub fn during_later(&self, during: During, skip: u32, act: Act) {
        self.state.borrow_mut().during(during, skip, act);
    }

    /// How many scheduled acts have not happened yet.
    pub fn scheduled(&self) -> usize {
        self.state.borrow().scheduled.len()
    }

    /// What a copy's area holds now.
    pub fn area_view(&self, place: &Binding) -> Result<AreaView> {
        self.state.borrow().area_view(place)
    }

    pub fn hold(&self, generation: &Binding, how: HeldBy) -> Result<()> {
        self.state.borrow_mut().hold(generation, how)
    }

    /// From now on a look at the generation's holders cannot inspect every process, as for a user who may not read
    /// other users' processes.
    pub fn hide_holders(&self, generation: &Binding) -> Result<()> {
        self.state.borrow_mut().hide_holders(generation)
    }

    pub fn release(&self, generation: &Binding) -> Result<()> {
        self.state.borrow_mut().release(generation)
    }
}

impl Default for MemoryBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl CopyBackend for MemoryBackend {
    fn place_for(&mut self, copy: CopyId, name: &str) -> Result<Binding> {
        self.state.borrow_mut().place_for(copy, name)
    }

    fn lock_copy(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>> {
        self.state.borrow_mut().lock_copy(place)
    }

    fn build(
        &mut self,
        trees: &mut dyn Trees,
        place: &Binding,
        generation: GenId,
        target: &TreeId,
        from: Option<&Gen>,
    ) -> Result<Option<Binding>> {
        self.state.borrow_mut().build(trees, place, generation, target, from)
    }

    fn act(&mut self, place: &Binding, pending: &Pending) -> Result<()> {
        self.state.borrow_mut().act(place, pending)
    }

    fn swap_back(&mut self, place: &Binding, next: &Gen) -> Result<()> {
        self.state.borrow_mut().swap_back(place, next)
    }

    fn rename_back(&mut self, place: &Binding, slot: GenId) -> Result<()> {
        self.state.borrow_mut().rename_back(place, slot)
    }

    fn observe(&mut self, place: &Binding, pending: &Pending) -> Result<Evidence> {
        self.state.borrow_mut().observe(place, pending)
    }

    fn observe_name(&mut self, place: &Binding, live: Option<&Gen>) -> Result<Found> {
        self.state.borrow_mut().observe_name(place, live)
    }

    fn entry_at_name(&self, place: &Binding) -> Result<Option<Binding>> {
        self.state.borrow().entry_at_name(place)
    }

    fn capture(&mut self, trees: &mut dyn Trees, generation: &Gen, since: &TreeId, mode: Capture) -> Result<TreeId> {
        self.state.borrow_mut().capture(trees, generation, since, mode)
    }

    fn area(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        self.state.borrow_mut().area(place)
    }

    fn look(&mut self, place: &Binding) -> Result<()> {
        self.state.borrow_mut().look(place)
    }

    fn looked(&mut self, place: &Binding) -> Result<bool> {
        self.state.borrow_mut().looked(place)
    }

    fn written(&self, place: &Binding) -> Result<Vec<(GenId, Epoch)>> {
        self.state.borrow().written(place)
    }

    fn captured(&mut self, generation: &Gen, epoch: Epoch) -> Result<()> {
        self.state.borrow_mut().captured(generation, epoch)
    }

    fn capture_entry(&mut self, trees: &mut dyn Trees, entry: &Binding) -> Result<TreeId> {
        self.state.borrow_mut().capture_entry(trees, entry)
    }

    fn unsettled(&mut self, place: &Binding) -> Result<Vec<AreaItem>> {
        self.state.borrow_mut().unsettled(place)
    }

    fn settle(&mut self, place: &Binding, item: &AreaItem) -> Result<()> {
        self.state.borrow_mut().settle(place, item)
    }

    fn same_entry(&self, entry: &Binding, generation: &Binding) -> Result<bool> {
        self.state.borrow().same_entry(entry, generation)
    }

    fn lock_prune(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>> {
        self.state.borrow_mut().lock_prune(place)
    }

    fn reach(&mut self, place: &Binding) -> Result<Reach> {
        self.state.borrow_mut().reach(place)
    }

    fn holders(&mut self, generation: &Gen, reach: &Reach) -> Result<Holders> {
        self.state.borrow_mut().holders(generation, reach)
    }

    fn locate(&mut self, place: &Binding, retired: &Retired) -> Result<Located> {
        self.state.borrow_mut().locate(place, retired)
    }

    fn move_to_prune(&mut self, place: &Binding, retired: &Retired) -> Result<Moved> {
        self.state.borrow_mut().move_to_prune(place, retired)
    }

    fn fence(&mut self, place: &Binding) -> Result<()> {
        self.state.borrow_mut().fence(place)
    }

    fn capture_for_prune(
        &mut self,
        trees: &mut dyn Trees,
        root: &PruneRoot,
        generation: &Gen,
        since: &TreeId,
        mode: Capture,
    ) -> Result<PruneCapture> {
        self.state.borrow_mut().capture_for_prune(trees, root, generation, since, mode)
    }

    fn set_aside_captured(
        &mut self,
        trees: &dyn Trees,
        root: &PruneRoot,
        generation: &Gen,
        committed: &PruneCapture,
    ) -> Result<Vec<(String, Left)>> {
        self.state.borrow_mut().set_aside_captured(trees, root, generation, committed)
    }

    fn free_set_aside(&mut self, trees: &mut dyn Trees, place: &Binding, reach: &Reach) -> Result<FreedAside> {
        self.state.borrow_mut().free_set_aside(trees, place, reach)
    }

    fn saved_aside(&mut self, place: &Binding, saved: &[SavedAside]) -> Result<()> {
        self.state.borrow_mut().saved_aside(place, saved)
    }

    fn root_in_place(&mut self, place: &Binding, root: &PruneRoot) -> Result<bool> {
        self.state.borrow_mut().root_in_place(place, root)
    }

    fn remove_root(&mut self, place: &Binding, root: PruneRoot, generation: &Gen) -> Result<RootRemoval> {
        self.state.borrow_mut().remove_root(place, root, generation)
    }

    fn forget_build(&mut self, place: &Binding, generation: &Gen) -> Result<()> {
        self.state.borrow_mut().forget_build(place, generation)
    }

    fn size(&mut self, generation: &Gen) -> Result<Size> {
        self.state.borrow_mut().size(generation)
    }
}
