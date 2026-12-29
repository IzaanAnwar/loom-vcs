//! The decisions of the lane protocol, as pure functions of what was found on disk.
//!
//! The engine and the model checker call these same functions, so the model checks the decisions the engine makes,
//! not a copy of them. Each takes evidence that a backend gathered by identity and returns what to do; none of them
//! touches a disk.

pub mod area;
pub mod prune;
pub mod publish;
pub mod recovery;

/// What was found at one place, matched by identity against the generations a pending publish names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Found {
    Absent,
    /// The generation being published.
    Next,
    /// The generation that was at the name before: the one an update replaces or an archive moves.
    Prior,
    /// Something loom did not make, or cannot recognise.
    Foreign,
}

/// Why a copy cannot be published to, or what recovery found that needs a person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Obstruction {
    /// Something loom did not make is at the copy's name.
    ForeignAtName,
    /// Something loom did not make is in the slot a pending publish named.
    ForeignInSlot,
    /// Nothing is at the copy's name: the copy was moved or removed by someone.
    RootMissing,
    /// The places hold a combination no step of loom's can leave.
    Unrecognised,
    /// An update's exchange happened, and the generation it replaced is gone from the slot: another process removed
    /// it. No operation records a publish whose replaced generation it cannot retire; `Lanes::abandon` keeps the
    /// published generation live.
    PriorMissing,
    /// Something loom did not make took each slot loom tried for a new generation.
    SlotTaken,
    /// A publish is still pending; recovery runs first.
    PendingPublish,
    /// Another process undid an act loom had already done again for the same pending publish. Loom does each kind of
    /// act again at most once per pending record, so a process that keeps moving the copy's places cannot hold a run;
    /// the publish stays pending for the next operation.
    Contended,
    /// The copy is not active: it is being made, or it is archived.
    NotActive,
    /// The copy's change has several visible commits, from a fetch of rewritten history; a person picks one.
    ChangeDivergent,
    /// The copy's change has no visible commit: it was abandoned.
    ChangeGone,
    /// The copy's change is no longer ours to rewrite: it is on trunk or someone else's branch. Saves are kept in
    /// backups until a person moves the copy to a change of its own.
    ChangeImmutable,
}
