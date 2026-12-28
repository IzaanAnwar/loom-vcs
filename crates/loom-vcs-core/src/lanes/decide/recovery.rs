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
}

/// What to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Recovery {
    /// The act happened: record its result. An obstruction, if any, is reported; nothing stores it, and the next
    /// operation observes the copy again.
    Finish(Option<Obstruction>),
    /// The act did not happen: do it again, by exchange for an update and by a no-replace rename otherwise.
    PublishAgain,
    /// `next` never became live and never will: retire it, and report why.
    RetireNext(Obstruction),
    /// The act did not happen, and `next` is in neither place: another process moved it out of its slot. The publish
    /// is dropped and the operation runs again; the sweep reports whatever is in the slot now.
    DropNext,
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
    match (kind, found.at_name, found.in_slot) {
        (PendingKind::Create, Next, Absent) => Recovery::Finish(None),
        (PendingKind::Create, Absent, Next) => Recovery::PublishAgain,
        (PendingKind::Create, Foreign, Next) => Recovery::RetireNext(Obstruction::ForeignAtName),
        (PendingKind::Create, Foreign, Absent) => Recovery::Refuse(Obstruction::RootMissing),
        // The rename left the slot empty, and another process put something there since.
        (PendingKind::Create, Next, Foreign) => Recovery::Finish(Some(Obstruction::ForeignInSlot)),
        // Before the act something removed or replaced the build in its slot, as a reboot does to an area on a volume
        // it clears. After the act these places need the build removed from the name, and the slot planted too for a
        // foreign entry there. Nothing of loom's is in either place, so a fresh build is right either way.
        (PendingKind::Create, Absent, Absent | Foreign) => Recovery::DropNext,

        (PendingKind::Update, Next, Prior) => Recovery::Finish(None),
        (PendingKind::Update, Prior, Next) => Recovery::PublishAgain,
        // Read as a name taken before the act, whose entry the exchange carried into the slot: the swap puts it back
        // at the name. The prior generation replaced in its slot after the act leaves the same evidence, and then the
        // swap moves that entry to the name. No identity tells the two apart, so loom settles toward what a person
        // sees at their copy's name.
        (PendingKind::Update, Next, Foreign) => Recovery::SwapBackThenRetireNext(Obstruction::ForeignInSlot),
        (PendingKind::Update, Foreign, Next) => Recovery::RetireNext(Obstruction::ForeignAtName),
        (PendingKind::Update, Absent, Next) => Recovery::RetireNext(Obstruction::RootMissing),
        (PendingKind::Update, Absent, Prior) => Recovery::Finish(Some(Obstruction::RootMissing)),
        (PendingKind::Update, Prior, Absent | Foreign) => Recovery::DropNext,
        // The exchange happened, then another process removed the replaced generation from the slot. A finish would
        // record it as retired where it is not; a person abandons, which keeps the published generation live.
        (PendingKind::Update, Next, Absent) => Recovery::Refuse(Obstruction::PriorMissing),
        (PendingKind::Update, Foreign, Prior) => Recovery::Finish(Some(Obstruction::ForeignAtName)),

        (PendingKind::Archive, Absent, Prior) => Recovery::Finish(None),
        (PendingKind::Archive, Prior, Absent) => Recovery::RenameAgain,
        (PendingKind::Archive, Absent, Foreign) => Recovery::RenameForeignBack,
        (PendingKind::Archive, Foreign, Prior) => Recovery::Finish(Some(Obstruction::ForeignAtName)),
        (PendingKind::Archive, Foreign, Absent) => Recovery::Refuse(Obstruction::ForeignAtName),
        (PendingKind::Archive, Prior, Foreign) => Recovery::Refuse(Obstruction::ForeignInSlot),

        // Neither place holds a generation the record names: another process moved them away. Report what blocks the
        // name.
        (_, Foreign, Absent | Foreign) => Recovery::Refuse(Obstruction::ForeignAtName),
        (_, Absent, Absent | Foreign) => Recovery::Refuse(Obstruction::RootMissing),
        _ => Recovery::Refuse(Obstruction::Unrecognised),
    }
}

#[cfg(test)]
mod tests;
