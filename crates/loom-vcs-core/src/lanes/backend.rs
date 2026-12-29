//! What lane code needs from a backend: building generations privately, the one atomic act that publishes them, seeing
//! by identity what is where, capturing what writers changed, and pruning a retired generation when a person or an
//! agent asks: saving what it holds, then removing only what was saved.
//!
//! The methods are the protocol's steps, so lane code can put a durable record between any two of them. A backend
//! never decides: it reports evidence, and lane code decides with the functions in `decide`, the same ones the model
//! checker runs.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};

use super::decide::Found;
use super::decide::area::AreaEntry;
use super::decide::locality::Reach;
use super::decide::prune::{Captured, Held, Left, Location};
use super::decide::recovery::Evidence;
use super::history::{ContentId, Trees};
use super::ids::{CopyId, GenId, TreeId};
use super::lane::{Binding, Gen, Pending, Retired};
use crate::{Error, Result};

pub use super::decide::prune::Capture;

pub trait CopyBackend {
    /// The place for a new copy named `name`: where its name and private area will be. Nothing is made, so a save that
    /// runs again asks again.
    fn place_for(&mut self, copy: CopyId, name: &str) -> Result<Binding>;
    /// The per-copy lock: held across every change to the copy, released when dropped or when its process dies. Makes
    /// the copy's private area if it is not there yet.
    fn lock_copy(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>>;

    /// Appends `generation` to the area's build log and flushes it, makes the generation's slot, builds `target` in it
    /// (carrying `from`'s untracked and ignored files), and flushes the build. The generation is never published here.
    /// `None` when something already occupies the slot's path: the caller builds again under a new number.
    fn build(
        &mut self,
        trees: &mut dyn Trees,
        place: &Binding,
        generation: GenId,
        target: &TreeId,
        from: Option<&Gen>,
    ) -> Result<Option<Binding>>;
    /// The act of a durable pending publish: an exchange for an update, a rename that never replaces for a create, and
    /// for an archive a rename of the name into the pending record's fresh slot. A failed act is not an error: the
    /// observation that follows judges what happened.
    fn act(&mut self, place: &Binding, pending: &Pending) -> Result<()>;
    /// Exchanges the name and `next`'s slot again, after an exchange moved a foreign entry into the slot.
    fn swap_back(&mut self, place: &Binding, next: &Gen) -> Result<()>;
    /// Renames what an archive moved into `slot` back to the name, never over anything.
    fn rename_back(&mut self, place: &Binding, slot: GenId) -> Result<()>;

    /// Flushes the copy's parent and area, then matches the name and the pending publish's slot by identity.
    fn observe(&mut self, place: &Binding, pending: &Pending) -> Result<Evidence>;
    /// Flushes, then matches what is at the name against the live generation, which counts as `Prior`.
    fn observe_name(&mut self, place: &Binding, live: Option<&Gen>) -> Result<Found>;
    /// The entry at the copy's name, whoever made it, so lane code can back up and record one loom did not make.
    fn entry_at_name(&self, place: &Binding) -> Result<Option<Binding>>;

    /// Reads a generation's tracked files, and its untracked files that are not ignored, into a tree: an ignore rule or
    /// a declared cache never hides a tracked file. A file absent now but present in `since` is a deletion only while
    /// `mode` says loom removed nothing; otherwise it is kept as it was in `since`.
    fn capture(&mut self, trees: &mut dyn Trees, generation: &Gen, since: &TreeId, mode: Capture) -> Result<TreeId>;
    /// Starts one look at the other processes holding the copy's generations, as an update or an archive begins. What
    /// it sees steers that operation's captures, and no other save looks: a save costs a walk, not a scan of every
    /// process. The look runs beside the live generation's capture and ends at `looked`, before the retired generations
    /// are listed, so their list and their captures act on what it saw. A backend whose writers cannot slip past a
    /// save has nothing to look at.
    fn look(&mut self, place: &Binding) -> Result<()>;
    /// Waits for the look and acts on what it saw: a retired generation it saw held is watched, and the files it found
    /// a process can write without moving their stamps wait for their generation's next capture. Returns whether this
    /// call ended a look that found such files in the live generation, which its capture beside the look missed.
    fn looked(&mut self, place: &Binding) -> Result<bool>;
    /// The copy's retired generations a save reads, each with its write epoch, listed after the look ends and before
    /// their captures, so a write during the reads leaves a later epoch. An operation captures only these. A backend that cannot tell lists every
    /// generation it holds. The directory backend lists a retired generation while the last look that ended named a
    /// process holding it, and until its first capture after a look found none; a write by a process that came and went
    /// between two looks waits in the generation for a prune, which reads every generation whole.
    fn written(&self, place: &Binding) -> Result<Vec<(GenId, Epoch)>>;
    /// Records that a saved capture holds the generation's writes up to `epoch`. Called only after the save, so a
    /// process that stops before it leaves the generation listed, and its next capture saves nothing twice.
    fn captured(&mut self, generation: &Gen, epoch: Epoch) -> Result<()>;

    /// Every entry of the copy's area, with what the build log says of each slot.
    fn area(&mut self, place: &Binding) -> Result<Vec<AreaItem>>;
    /// The entries of the copy's area that are new or replaced since `settle` recorded them, so a sweep judges only
    /// what changed. A backend that cannot tell lists every entry. Directory areas map it to file system events, or
    /// compare each entry's identity with the one recorded.
    fn unsettled(&mut self, place: &Binding) -> Result<Vec<AreaItem>>;
    /// Records that a sweep judged `item` as it is now: it is listed again only once something replaces it.
    fn settle(&mut self, place: &Binding, item: &AreaItem) -> Result<()>;
    /// Whether an area entry, as `area` listed it, is the generation `generation`, by identity.
    fn same_entry(&self, entry: &Binding, generation: &Binding) -> Result<bool>;
    /// Reads an entry loom did not make into a tree, so a backup keeps what it holds.
    fn capture_entry(&mut self, trees: &mut dyn Trees, entry: &Binding) -> Result<TreeId>;

    /// Held by one prune or close of the copy at a time, while lane operations take the copy lock as usual.
    fn lock_prune(&mut self, place: &Binding) -> Result<Box<dyn CopyLock>>;
    /// What freeing may rest on in the volume of the copy's area, decided afresh: a run asks once, at its start, and
    /// both its look at each generation and its freeing act on that answer.
    fn reach(&mut self, place: &Binding) -> Result<Reach>;
    /// Processes seen holding the generation, and whether every process could be inspected: a reason to skip it,
    /// never a proof that none holds it. Where `reach` is a lease, the lease freeing takes covers what the scan
    /// misses, so the view counts as complete.
    fn holders(&mut self, generation: &Gen, reach: &Reach) -> Result<Holders>;
    /// Where a retired generation is, by identity: its slot, then each entry of the prune area. Also says where that
    /// is, for the report, and holds its root when it is in the prune area.
    fn locate(&mut self, place: &Binding, retired: &Retired) -> Result<Located>;
    /// Renames whatever is in the generation's slot into the prune area under a fresh name, never over anything,
    /// checks by identity that it was the generation, and renames anything else back, never over anything. Holds the
    /// root it moved.
    fn move_to_prune(&mut self, place: &Binding, retired: &Retired) -> Result<Moved>;
    /// Flushes the slots and the prune area, so a move is durable before anything is recorded after it.
    fn fence(&mut self, place: &Binding) -> Result<()>;
    /// Reads the generation through the root the run holds, wherever it is now, in one walk: into a tree as `capture` does, its ignored files that are not caches into a backup, and every identity the read covered into
    /// the set. A file joins the set as saved only when this read put its bytes in the tree or the backup; a file
    /// the read did not admit keeps in the tree what `since` holds; a file under a declared cache joins as listed,
    /// never read.
    fn capture_for_prune(
        &mut self,
        trees: &mut dyn Trees,
        root: &PruneRoot,
        generation: &Gen,
        since: &TreeId,
        mode: Capture,
    ) -> Result<PruneCapture>;
    /// Whether the root the run holds is still at the name it had in the prune area. One another process moved out is
    /// left whole from then on, wherever it went.
    fn root_in_place(&mut self, place: &Binding, root: &PruneRoot) -> Result<bool>;
    /// Clears through the root the run holds, bottom up and never through a link or into another mount, only what the
    /// committed capture's set saved and has not changed since, and of files only those whose bytes its tree or its
    /// backup holds at their path, or that are under a declared cache. A saved file is not unlinked: it is set aside,
    /// with a record, flushed before it moves, of the content that was saved. A cache's file is removed, and a
    /// directory that holds nothing but cache is set aside whole. Returns what it left, with why.
    fn set_aside_captured(
        &mut self,
        trees: &dyn Trees,
        root: &PruneRoot,
        generation: &Gen,
        committed: &PruneCapture,
    ) -> Result<Vec<(String, Left)>>;
    /// Removes the root the run holds from the prune area, only while it is still at the name it had there and empty,
    /// then flushes the prune area.
    fn remove_root(&mut self, place: &Binding, root: PruneRoot, generation: &Gen) -> Result<RootRemoval>;
    /// Frees what earlier runs set aside, by `decide::prune::may_free`: a file only while no other process holds it,
    /// by the proof `reach` names, and with the bytes the record says were saved. Bytes that moved since, and entries
    /// no record names, come back for a backup the caller commits before it calls `saved_aside`. Where `reach` proves
    /// nothing, every entry is kept.
    fn free_set_aside(&mut self, trees: &mut dyn Trees, place: &Binding, reach: &Reach) -> Result<FreedAside>;
    /// Records that the backup of what `free_set_aside` returned is committed, so a later run frees each entry while
    /// its bytes are still the ones backed up, and never backs up again an entry no record named.
    fn saved_aside(&mut self, place: &Binding, saved: &[SavedAside]) -> Result<()>;
    /// Drops the generation from the build log, so that if it comes back a sweep finds an entry loom did not make. Done
    /// for a generation pruned as missing, before its record is cleared.
    fn forget_build(&mut self, place: &Binding, generation: &Gen) -> Result<()>;
    /// The generation's size, how it was measured, and how many of its files have other names.
    fn size(&mut self, generation: &Gen) -> Result<Size>;
}

/// One entry of a copy's area, and the backend's binding for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AreaItem {
    pub entry: AreaEntry,
    pub binding: Binding,
}

/// The per-copy lock, released when dropped.
pub trait CopyLock {}

/// The processes seen holding a generation, and how complete the view was.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Holders {
    pub seen: Vec<Holder>,
    /// False when some process could not be inspected, and nothing else covers what it may hold: where the volume
    /// grants write leases, the lease taken before each set-aside file is freed does.
    pub complete: bool,
    /// Why loom cannot see every process from where it runs: a macOS sandbox, a pid namespace of its own, or a `/proc`
    /// that hides processes.
    pub hidden: Option<String>,
    /// The first processes the kernel would not show in full, and what it refused, so a person sees why the view is
    /// incomplete.
    pub refused: Vec<Refusal>,
}

/// A process of this user the scan could not read in full.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// `0` when the refusal was the listing of processes itself.
    pub pid: u32,
    pub command: String,
    /// What was refused, and the error.
    pub why: String,
}

/// Where a retired generation is, as a prune run located it.
#[derive(Debug)]
pub struct Located {
    pub location: Location,
    /// Where that is, for a person to look: empty when it is nowhere loom keeps generations.
    pub at: String,
    /// Its root, when it is in the prune area.
    pub root: Option<PruneRoot>,
}

/// A generation's root as a prune run located it in the prune area. The run keeps it and passes it to each step that
/// acts on the root, so every step acts on that one root wherever it is now, and can tell from the name it had whether
/// another process moved it out. Dropping it lets go of the root.
pub struct PruneRoot(Box<dyn Any>);

impl PruneRoot {
    pub fn new(held: impl Any) -> Self {
        Self(Box::new(held))
    }

    /// What the backend that located the root keeps of it.
    pub fn held<T: Any>(&self) -> Result<&T> {
        self.0.downcast_ref().ok_or_else(|| Error::Refused("a prune root another backend located".into()))
    }
}

impl std::fmt::Debug for PruneRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PruneRoot")
    }
}

/// What became of a move into the prune area.
#[derive(Debug)]
pub enum Moved {
    /// The generation is in the prune area at `at`, its root held.
    Moved { root: PruneRoot, at: String },
    /// Something else was in the slot. It was renamed back, or, when its slot was taken again, left in the prune
    /// area at `at`, where every prune reports it.
    Mismatch { found: Binding, at: Option<String> },
    /// Nothing was in the slot.
    Gone,
    /// The volume has no rename that never replaces.
    Unsupported,
    /// The rename was refused, with the error it returned.
    Denied { errno: i32 },
    /// The prune area is not the one the backend made: another owner, other permissions, another mount, or another
    /// directory at its name. Nothing was moved into it.
    PruneAreaUnsafe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootRemoval {
    Removed,
    /// Something was written into it since the walk.
    NotEmpty,
    /// It is no longer where the run located it in the prune area: another process moved it.
    MovedOut,
}

/// What one prune read saved, and what it covered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruneCapture {
    /// The tracked files, and the untracked ones not ignored, for the change.
    pub tree: TreeId,
    /// The ignored files that are not caches, for a backup. `None` when there are none.
    pub ignored: Option<TreeId>,
    pub set: CaptureSet,
}

impl PruneCapture {
    /// What keeps an entry's bytes once the walk removes it, once this capture is committed: the change's tree or the
    /// backup, holding at `path` the content the read saw, or else the cache it is under.
    pub fn held(&self, trees: &dyn Trees, key: &[u8], path: &str) -> Result<Held> {
        if let Some(read) = self.set.read.get(key) {
            for tree in std::iter::once(&self.tree).chain(&self.ignored) {
                if trees.file(tree, path)?.is_some_and(|file| file.content_id() == *read) {
                    return Ok(Held::Saved);
                }
            }
        }
        Ok(if self.set.caches.contains(key) { Held::Cache } else { Held::Nowhere })
    }
}

/// What a prune's capture covered: each identity, saved or left, keyed by the backend's bytes for it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureSet {
    pub entries: BTreeMap<Box<[u8]>, Captured>,
    /// The content each file the read saved held as it was read, by the same keys.
    pub read: BTreeMap<Box<[u8]>, ContentId>,
    /// The saved entries under a declared cache: listed, never read.
    pub caches: BTreeSet<Box<[u8]>>,
    /// Where each file the read saved was read, by the same keys: what a record of a set-aside file names it by.
    pub paths: BTreeMap<Box<[u8]>, String>,
    /// The directories under a declared cache that hold nothing but cache, with no tracked path under them, by key
    /// with their paths: each is set aside whole, unread.
    pub cache_dirs: BTreeMap<Box<[u8]>, String>,
    /// What the capture left, by path, with why: never removed by this run.
    pub left: Vec<(String, Left)>,
}

/// What freeing the set-aside entries did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FreedAside {
    /// Entries unlinked or removed.
    pub freed: u64,
    /// Entries that stay, by name, with why.
    pub left: Vec<(String, Left)>,
    /// The bytes to back up first: those read while unused that the record does not hold, under the path each had in
    /// its generation, and entries no record names, under their names. `None` when there are none.
    pub backup: Option<TreeId>,
    /// What to record once that backup is committed.
    pub saved: Vec<SavedAside>,
    /// Entries unlinked whose lease broke before it was let go: something opened them inside the set-aside area,
    /// which loom's contract leaves out of scope. Each is reported.
    pub broken: Vec<String>,
    /// The size of what is still set aside, for a later run to free, counted as the files' lengths.
    pub waiting: u64,
    /// Entries the record named that went with a lost set-aside area: their bytes were saved before they were set
    /// aside, but whatever reached them after is gone, and the report says so.
    pub lost: u64,
    /// The paths in their generations of kept entries whose stamps moved since they were set aside: a late write may
    /// be in one, so a person can look.
    pub written_after: Vec<String>,
}

/// A set-aside entry whose bytes a backup holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedAside {
    pub name: String,
    /// The content the backup holds; `None` for an entry no record named, which is never freed.
    pub content: Option<ContentId>,
}

/// What a generation holds on disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub bytes: Bytes,
    /// Files with other names outside the generation: removing the generation frees none of their bytes.
    pub shared_names: u64,
}

/// A size, and how it was measured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bytes {
    pub n: u64,
    pub how: Measure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    /// Blocks no clone shares.
    PrivateSize,
    /// Extents no other file maps.
    Unshared,
    /// Every allocated block, shared or not: an overstatement.
    Allocated,
}

/// A process seen holding a generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub command: String,
    pub how: HeldBy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldBy {
    CurrentDirectory,
    Descriptor,
    Mapping,
    Mount,
}

/// How far writes into a generation have gone: it only grows, and a write gives a later epoch than any read before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Epoch(pub u64);
