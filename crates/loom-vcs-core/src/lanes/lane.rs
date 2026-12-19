//! A lane: one working copy's record in the operation log.
//!
//! A copy is a sequence of generations. The lane names the live one, the one being published (`pending`), and the
//! change the copy follows. Where a generation is, and how to recognise it, is the backend's business: the lane holds
//! it as an opaque, versioned [`Binding`] and lane code never reads one.

use super::ids::{BootId, ChangeId, CopyId, GenId, TreeId};
use super::name_key::NameKey;

/// One working copy.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Lane {
    pub id: CopyId,
    /// Unique among lanes that are not archived, so two copies never share a name on a case-insensitive volume.
    pub name_key: NameKey,
    /// Where the copy lives, in the backend's terms.
    pub place: Binding,
    pub state: LaneState,
    pub change: ChangeId,
    pub live: Option<Gen>,
    pub pending: Option<Pending>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LaneState {
    /// The name is claimed and the copy is being made.
    Reserved,
    Active,
    /// Closed. Its generations are retired; the name key is free again.
    Archived,
}

/// A generation as the lane knows it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Gen {
    pub id: GenId,
    pub binding: Binding,
    /// The tree loom built into this generation, or last read from it.
    pub seen: TreeId,
}

/// A backend's description of a place or a generation: identity and location, opaque to lane code.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Binding {
    pub backend: BackendKind,
    /// The backend's own format version, so a backend can change its bytes without a lane format change.
    pub version: u16,
    pub bytes: Box<[u8]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BackendKind {
    /// Whole directory trees, published by an atomic exchange of names.
    Directory,
    /// Generations held in memory over a base tree that is never enumerated: the reference backend for tests and scale.
    Memory,
}

/// A publish that was decided and made durable but may not have finished.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Pending {
    pub kind: PendingKind,
    /// The generation being published by a create or an update.
    pub next: Option<Gen>,
    /// The generation at the name before: the one an update replaces, or the one an archive moves away.
    pub prior: Option<Gen>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PendingKind {
    Create,
    Update,
    Archive,
}

impl Pending {
    /// The generation whose slot this publish names: `next` for a create or an update, the archived one otherwise.
    pub fn slotted(&self) -> Option<&Gen> {
        match self.kind {
            PendingKind::Create | PendingKind::Update => self.next.as_ref(),
            PendingKind::Archive => self.prior.as_ref(),
        }
    }
}

/// A generation that is no longer at the copy's name. It is captured until it is reclaimed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Retired {
    pub generation: Gen,
    /// The slot it is in: the slot of the generation that replaced it at the name, or its own after an archive or a
    /// publish that did not happen.
    pub slot: GenId,
    /// The change the copy followed when this generation retired; late writes into it are carried there.
    pub change: ChangeId,
    /// The boot current when it retired, never the boot it was built in: a process of this boot may still hold it.
    pub boot: BootId,
    /// Set durably before the first unlink of a reclaim. From then on, an absent entry is never read as a deletion.
    pub unlinking: bool,
    /// The tree read at the last capture: later captures record only what was added or changed since.
    pub last_capture: TreeId,
}
