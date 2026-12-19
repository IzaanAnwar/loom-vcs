//! What lane code needs from a backend: building generations privately, the one atomic act that publishes them, seeing
//! by identity what is where, capturing what writers changed, and reclaiming a retired generation once a proof shows
//! no process can reach it (reclaim: planned, design under review).
//!
//! The methods are the protocol's steps, so lane code can put a durable record between any two of them. A backend
//! never decides: it reports evidence, and lane code decides with the functions in `decide`, the same ones the model
//! checker runs.

use super::decide::Found;
use super::decide::area::AreaEntry;
use super::decide::proof;
use super::decide::reclaim::Here;
use super::decide::recovery::Evidence;
use super::history::Trees;
use super::ids::{BootId, CopyId, GenId, TreeId};
use super::lane::{Binding, Gen, Pending, Retired};
use crate::Result;

pub trait CopyBackend {
    fn boot(&self) -> Result<BootId>;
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
    /// for an archive a rename of the name into the archived generation's slot. A failed act is not an error: the
    /// observation that follows judges what happened.
    fn act(&mut self, place: &Binding, pending: &Pending) -> Result<()>;
    /// Exchanges the name and `next`'s slot again, after an exchange moved a foreign entry into the slot.
    fn swap_back(&mut self, place: &Binding, next: &Gen) -> Result<()>;
    /// Renames what an archive moved into `archived`'s slot back to the name, never over anything.
    fn rename_back(&mut self, place: &Binding, archived: &Gen) -> Result<()>;

    /// Flushes the copy's parent and area, then matches the name and the pending publish's slot by identity.
    fn observe(&mut self, place: &Binding, pending: &Pending) -> Result<Evidence>;
    /// Flushes, then matches what is at the name against the live generation, which counts as `Prior`.
    fn observe_name(&mut self, place: &Binding, live: Option<&Gen>) -> Result<Found>;

    /// Reads a generation's tracked files, and its untracked files that are not ignored, into a tree: an ignore rule or
    /// a declared cache never hides a tracked file. A file absent now but present in `since` is a deletion only where
    /// `mode` says loom cannot have removed it; elsewhere it is kept as it was in `since`.
    fn capture(&mut self, trees: &mut dyn Trees, generation: &Gen, since: &TreeId, mode: Capture) -> Result<TreeId>;
    /// Reads a generation's untracked ignored files that are not declared caches into a tree of their own, so nothing
    /// written into a generation is lost when it is unlinked. `None` when it has none.
    fn archive_ignored(&mut self, trees: &mut dyn Trees, generation: &Gen) -> Result<Option<TreeId>>;
    /// The copy's generations written since their last recorded capture, each with its write epoch, read before any
    /// capture so a write during the reads leaves a later epoch. An operation captures only these retired generations.
    /// A backend that cannot tell lists every generation it holds. Directory generations map the epoch to file system
    /// events or modification times.
    fn written(&self, place: &Binding) -> Result<Vec<(GenId, Epoch)>>;
    /// Records that a saved capture holds the generation's writes up to `epoch`. Called only after the save, so a
    /// process that stops before it leaves the generation listed, and its next capture saves nothing twice.
    fn captured(&mut self, generation: &Gen, epoch: Epoch) -> Result<()>;
    /// Removes a retired generation's declared caches, skipping any path `tracked` holds.
    fn free_caches(&mut self, trees: &dyn Trees, generation: &Gen, tracked: &TreeId) -> Result<()>;

    /// Every entry of the copy's area, with what the build log says of each slot.
    fn area(&mut self, place: &Binding) -> Result<Vec<AreaItem>>;
    /// The entries of the copy's area that are new or replaced since `settle` recorded them, so a sweep judges only
    /// what changed. A backend that cannot tell lists every entry. Directory areas map it to file system events, or
    /// compare each entry's identity with the one recorded.
    fn unsettled(&mut self, place: &Binding) -> Result<Vec<AreaItem>>;
    /// Records that a sweep judged `item` as it is now: it is listed again only once something replaces it.
    fn settle(&mut self, place: &Binding, item: &AreaItem) -> Result<()>;
    /// The number loom built an area entry under, as the entry records it; `None` when it records none. Only a key to
    /// look the entry up by: the identity check that follows decides what it is.
    fn built_as(&self, entry: &Binding) -> Result<Option<GenId>>;
    /// Whether an area entry, as `area` listed it, is the generation `generation`, by identity.
    fn same_entry(&self, entry: &Binding, generation: &Binding) -> Result<bool>;
    /// Reads an entry loom did not make into a tree, so a backup keeps what it holds.
    fn capture_entry(&mut self, trees: &mut dyn Trees, entry: &Binding) -> Result<TreeId>;
    /// Removes an unpublished build that `decide::area` allowed to be removed, only while its slot still holds `entry`
    /// by identity: whatever replaced it after the listing is left in place.
    fn remove_build(&mut self, place: &Binding, generation: GenId, entry: &Binding) -> Result<()>;

    /// Where a retired generation is: in its slot, and in `reclaim/<generation>`, each by identity.
    fn find_retired(&mut self, place: &Binding, retired: &Retired) -> Result<(Here, Here)>;
    /// Renames it from its slot to `reclaim/<generation>`, never over anything, and flushes both, so the move is
    /// durable before anything is recorded after it. A rename that found its source gone or its target taken is not
    /// an error: lane code looks again with `find_retired`.
    fn move_to_reclaim(&mut self, place: &Binding, retired: &Retired) -> Result<()>;
    /// Renames it back to its slot, never over anything.
    fn move_back_from_reclaim(&mut self, place: &Binding, retired: &Retired) -> Result<()>;
    /// Processes seen holding the generation: a reason to keep it and a report, never a proof.
    fn holders(&mut self, generation: &Gen) -> Result<Vec<Holder>>;
    /// Starts excluding writers from the generation, before its final capture: on Linux a write lease on each file.
    /// Any write from then on breaks the exclusion, and `prove` and `unlink` see that it broke.
    fn exclude_writers(&mut self, generation: &Gen) -> Result<()>;
    /// Lets writers in again, when the generation is kept.
    fn admit_writers(&mut self, generation: &Gen) -> Result<()>;
    /// The platform's evidence that no process can reach the generation, and none wrote to it since `exclude_writers`.
    fn prove(&mut self, generation: &Gen, retired: &Retired) -> Result<proof::Evidence>;
    /// Unlinks every file and directory of the generation at `reclaim/<generation>`, bottom up, only while that path
    /// holds the generation by identity; anything else there is left. Flushes before returning, so a removal lane code
    /// records afterwards is durable first.
    fn unlink(&mut self, place: &Binding, generation: &Gen) -> Result<()>;
}

/// One entry of a copy's area, and the backend's binding for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AreaItem {
    pub entry: AreaEntry,
    pub binding: Binding,
}

/// The per-copy lock, released when dropped.
pub trait CopyLock {}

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

/// Which files absent from a generation a capture records as deletions: only those loom cannot have removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capture {
    /// The live generation: loom removes nothing from it, so every absent file is a deletion.
    Live,
    /// A retired generation not marked `unlinking`: loom frees its declared caches, so an absent file under a cache is
    /// not a deletion, and any other is.
    Retired,
    /// A generation marked `unlinking`, which may be partly unlinked: no absent file is a deletion.
    Unlinking,
}
