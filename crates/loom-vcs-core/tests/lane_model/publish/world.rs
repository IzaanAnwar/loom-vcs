//! The state of one copy while it is created, updated or archived: names, generations' contents, the lane record, the
//! publishing process, and what the outside world has done to it.

use std::collections::{BTreeMap, BTreeSet};

use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::lane::PendingKind;

use crate::ns::{Entry, Names, Num, Place};

/// A file's content lost by a power cut before it was flushed.
pub const TORN: u8 = 255;
/// A tracked file where the change and a capture both moved it: the store keeps both sides.
pub const CONFLICT: u8 = 100;
/// What the foreign writer writes.
pub const WRITTEN: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LaneState {
    Reserved,
    Active,
    Archived,
}

/// A generation as the lane records it: its number and the tracked file's value loom built or last read.
pub type Recorded = (Num, u8);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Pending {
    pub kind: PendingKind,
    /// The slot it names: the one `next` was built in, or the fresh one an archive moves the copy into.
    pub slot: Num,
    pub next: Option<Recorded>,
    pub prior: Option<Recorded>,
}

/// What the store holds durably: the lane, the change's tree, and the build log.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Lane {
    pub state: LaneState,
    pub live: Option<Recorded>,
    pub pending: Option<Pending>,
    pub retired: BTreeMap<Num, RetiredAt>,
    /// The change's tracked file.
    pub tree: u8,
    pub obstruction: Option<Obstruction>,
    pub build_log: BTreeSet<Num>,
    pub foreign_found: BTreeSet<Place>,
}

/// A retired generation: its tracked file as last read, the slot it is in, and whether its writes are carried into the
/// change; a build never published is only saved to a backup when pruned.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RetiredAt {
    pub seen: u8,
    pub slot: Num,
    pub carry: bool,
}

/// One generation's tracked file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Content {
    pub value: u8,
    /// Whether the value is flushed; a power cut tears a value that is not.
    pub flushed: bool,
    /// Whether the foreign writer wrote it since loom last read it: the oracle's account, not loom's.
    pub written: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Op {
    Create,
    Update,
    Archive,
}

/// The step a process runs next. The forward order of each operation is in `steps::after`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    Cleanup,
    Recover,
    Ready,
    Save,
    LogBuild,
    MakeBuild,
    BuildFence,
    WritePending,
    Act,
    Check,
    Finish,
    WindowCapture,
    SwapBack,
    RetireNext,
    RenameBack,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Process {
    pub op: Op,
    pub kind: PendingKind,
    pub at: Step,
    /// The number being built, or the fresh slot an archive moves the copy into.
    pub building: Num,
    /// Slots tried for the generation being built.
    pub build_attempts: usize,
    /// Builds made again because the change moved before the publish was recorded.
    pub rebuilds: u32,
    pub finish_with: Option<Obstruction>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct World {
    pub names: Names,
    pub lane: Lane,
    pub content: BTreeMap<Num, Content>,
    pub process: Option<Process>,
    pub queue: Vec<Op>,
    pub next_number: Num,
    pub writes_left: u8,
    pub faults_left: u8,
    pub takes_left: u8,
    pub plants_left: u8,
    /// Saves another copy of the change may still make.
    pub moves_left: u8,
    /// The change's tree at the point the last operation committed to: where it recorded a publish, or found nothing
    /// to publish. A copy moves only when asked, so a settled lane may be behind by moves made after that point.
    pub asked: Option<u8>,
    pub chained: bool,
    pub foreign_home: BTreeMap<Num, Place>,
    pub foreign_removed: bool,
    pub took_name: bool,
}

impl World {
    /// The generations the lane names at each slot: each retired generation at its slot, and a pending publish's
    /// generations at the slot it builds in or archives into.
    pub fn named_at_slots(&self, with_pending_build: bool) -> BTreeMap<Num, Vec<Num>> {
        let mut named: BTreeMap<Num, Vec<Num>> = BTreeMap::new();
        for (g, r) in &self.lane.retired {
            named.entry(r.slot).or_default().push(*g);
        }
        if let Some(p) = &self.lane.pending {
            let slot = (p.kind == PendingKind::Archive || with_pending_build).then_some(p.slot);
            if let Some(slot) = slot {
                let gens = p.next.iter().chain(&p.prior).map(|(g, _)| *g);
                named.entry(slot).or_default().extend(gens);
            }
        }
        named
    }

    /// Every generation the lane names: live, pending, or retired. A process may hold any of them.
    pub fn named_generations(&self) -> BTreeSet<Num> {
        let lane = &self.lane;
        let pending = lane.pending.iter().flat_map(|p| p.next.iter().chain(&p.prior));
        lane.live.iter().chain(pending).map(|(g, _)| *g).chain(lane.retired.keys().copied()).collect()
    }

    /// Every foreign entry is where its owner put it, except one an exchange swapped off the name into a slot after
    /// another owner took the name since: loom never moves anything over that entry, so the first stays kept in the
    /// slot, for the sweep to report.
    pub fn foreign_at_home(&self) -> bool {
        self.foreign_home.iter().all(|(n, home)| {
            let at_home = self.names.at(*home) == Some(Entry::Foreign(*n));
            let name_retaken = *home == Place::Name && matches!(self.names.at(Place::Name), Some(Entry::Foreign(_)));
            at_home || (name_retaken && matches!(self.names.place_of(Entry::Foreign(*n)), Some(Place::Slot(_))))
        })
    }
}
