//! What lane code needs from a backend: building generations privately, the one atomic act that publishes them, seeing
//! by identity what is where, capturing what writers changed, and reclaiming a retired generation once a proof shows
//! no process can reach it.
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

    /// Reads a generation's tracked and untracked files into a tree. With `deletions` false, a file absent now but
    /// present in `since` is kept as it was in `since`: loom itself may have removed it.
    fn capture(&mut self, trees: &mut dyn Trees, generation: &Gen, since: &TreeId, deletions: bool) -> Result<TreeId>;
    /// Removes a retired generation's declared caches, skipping any path `tracked` holds.
    fn free_caches(&mut self, trees: &dyn Trees, generation: &Gen, tracked: &TreeId) -> Result<()>;

    /// Every entry of the copy's area, with what the build log says of each slot.
    fn area(&mut self, place: &Binding) -> Result<Vec<AreaItem>>;
    /// Reads an entry loom did not make into a tree, so a backup keeps what it holds.
    fn capture_entry(&mut self, trees: &mut dyn Trees, entry: &Binding) -> Result<TreeId>;
    /// Removes an unpublished build that `decide::area` allowed to be removed.
    fn remove_build(&mut self, place: &Binding, generation: GenId) -> Result<()>;

    /// Where a retired generation is: in its slot, and in `reclaim/<generation>`, each by identity.
    fn find_retired(&mut self, place: &Binding, retired: &Retired) -> Result<(Here, Here)>;
    fn move_to_reclaim(&mut self, place: &Binding, retired: &Retired) -> Result<()>;
    /// Renames it back to its slot, never over anything.
    fn move_back_from_reclaim(&mut self, place: &Binding, retired: &Retired) -> Result<()>;
    /// Processes seen holding the generation: a reason to keep it and a report, never a proof.
    fn holders(&mut self, generation: &Gen) -> Result<Vec<Holder>>;
    /// The platform's evidence that no process can reach the generation.
    fn prove(&mut self, generation: &Gen, retired: &Retired) -> Result<proof::Evidence>;
    /// Unlinks every file and directory of a generation in `reclaim/`, bottom up.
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
