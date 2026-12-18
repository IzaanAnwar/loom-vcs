//! What to do with a publish that was made durable but may not have finished: every row of the recovery table.
//!
//! The evidence is what is at the copy's name and in the slot the pending record names, each matched by identity. The
//! same function judges a publish right after its act: a publish finishes only if its own row says so. Any combination
//! that no row names is refused with no act, because acting on an unrecognised state could move an entry loom did not
//! make.

use super::{Found, Obstruction};
use crate::lanes::lane::PendingKind;

/// What recovery found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Evidence {
    pub at_name: Found,
    /// The slot the pending record names: `next`'s for a create or an update, the archived generation's otherwise.
    pub in_slot: Found,
    /// Whether `next` is still in its build directory, which a power cut before the slot rename was flushed leaves.
    pub in_build: bool,
}

/// What to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Recovery {
    /// The act happened: record its result. An obstruction, if any, is reported and stops later publishes.
    Finish(Option<Obstruction>),
    /// The act did not happen: do it again, by exchange for an update and by a no-replace rename otherwise.
    PublishAgain,
    /// Rename `next` from its build directory into its slot, then look again.
    MoveBuildToSlot,
    /// `next` never became live and never will: retire it, and report why.
    RetireNext(Obstruction),
    /// The act swapped `next` with something loom did not make: swap back, retire `next`, and report.
    SwapBackThenRetireNext(Obstruction),
    /// The archived copy is still at its name: rename it into its slot again.
    RenameAgain,
    /// The archive moved something loom did not make into the slot: rename it back to the name, never over anything.
    RenameForeignBack,
    /// Act on nothing and report.
    Refuse(Obstruction),
}

/// The recovery table's row for this evidence.
pub fn decide(kind: PendingKind, found: Evidence) -> Recovery {
    use Found::{Absent, Foreign, Next, Prior};
    if found.in_slot == Absent && found.in_build && found.at_name != Next && kind != PendingKind::Archive {
        return Recovery::MoveBuildToSlot;
    }
    match (kind, found.at_name, found.in_slot) {
        (PendingKind::Create, Next, Absent) => Recovery::Finish(None),
        (PendingKind::Create, Absent, Next) => Recovery::PublishAgain,
        (PendingKind::Create, Foreign, Next) => Recovery::RetireNext(Obstruction::ForeignAtName),
        (PendingKind::Create, Absent | Foreign, Absent) => Recovery::Refuse(Obstruction::RootMissing),

        (PendingKind::Update, Next, Prior) => Recovery::Finish(None),
        (PendingKind::Update, Prior, Next) => Recovery::PublishAgain,
        (PendingKind::Update, Next, Foreign) => Recovery::SwapBackThenRetireNext(Obstruction::ForeignInSlot),
        (PendingKind::Update, Foreign, Next) => Recovery::RetireNext(Obstruction::ForeignAtName),
        (PendingKind::Update, Absent, Next) => Recovery::RetireNext(Obstruction::RootMissing),
        (PendingKind::Update, Absent, Prior) => Recovery::Finish(Some(Obstruction::RootMissing)),
        (PendingKind::Update, Foreign, Prior) => Recovery::Finish(Some(Obstruction::ForeignAtName)),

        (PendingKind::Archive, Absent, Prior) => Recovery::Finish(None),
        (PendingKind::Archive, Prior, Absent) => Recovery::RenameAgain,
        (PendingKind::Archive, Absent, Foreign) => Recovery::RenameForeignBack,
        (PendingKind::Archive, Foreign, Prior) => Recovery::Finish(Some(Obstruction::ForeignAtName)),

        _ => Recovery::Refuse(Obstruction::Unrecognised),
    }
}

#[cfg(test)]
mod tests;
