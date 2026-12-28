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
    /// Carries what was written, and publishes no generation.
    Save,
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
    DropNext,
    RenameBack,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Process {
    pub op: Op,
    /// The kind of the publish in progress; `None` while saving.
    pub kind: Option<PendingKind>,
    pub at: Step,
    /// The number being built, or the fresh slot an archive moves the copy into.
    pub building: Num,
    /// Slots tried for the generation being built.
    pub build_attempts: usize,
    /// Builds made again because the change moved before the publish was recorded.
    pub rebuilds: u32,
    pub finish_with: Option<Obstruction>,
    /// A publish an earlier run left pending is being recovered; the operation itself runs after it.
    pub recovering: bool,
    /// The operation chained one more update, which it does at most once.
    pub chained: bool,
    /// The acts done again for the current pending record: each kind at most once.
    pub reacted: Vec<Step>,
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
    /// Builds the outside world may still replace in their slot.
    pub replaces_left: u8,
    /// Saves another copy of the change may still make.
    pub moves_left: u8,
    /// Exchanges of the name with the pending slot another process may still make.
    pub swaps_left: u8,
    /// What the outside world made so far: each foreign entry, place it moves to, write and save gets a value of its
    /// own, so no two of them can be mistaken for each other.
    pub made: u8,
    /// The publish windows a write landed in: the first update's, and the chained one's.
    pub window_writes: [bool; 2],
    /// The change's tree at the point the last operation committed to: where it recorded a publish, or found nothing
    /// to publish. A copy moves only when asked, so a settled lane may be behind by moves made after that point.
    pub asked: Option<u8>,
    pub foreign_home: BTreeMap<Num, Place>,
    /// Foreign entries put in a build's slot in place of the build.
    pub replaced: BTreeSet<Num>,
    pub foreign_removed: bool,
    pub took_name: bool,
    /// The name was taken after the run's last look at it, so no run could have seen it.
    pub taken_since_look: bool,
    /// Whether the obstruction recorded, or the finding about to be, was caused by what the outside world had done by
    /// the look that found it, at the place it names.
    pub excused: bool,
    /// Another process moved an entry at the name or in the pending record's slot since the record was written.
    pub undone: bool,
    /// An archive closed the copy while it was still reserved.
    pub closed_reserved: bool,
    /// A person abandoned what no operation could finish.
    pub abandoned: bool,
    /// What finishing an earlier run's publish found in the current operation: a finding, not a stop.
    pub recovered: Option<Obstruction>,
}

impl World {
    /// A value of its own for the next thing the outside world makes.
    pub fn make(&mut self) -> u8 {
        self.made += 1;
        self.made
    }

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

    /// Every foreign entry is where its owner put it, except the two the gap between a check and an exchange leaves:
    /// - one an exchange swapped off the name into a slot after another owner took the name since: loom never moves
    ///   anything over that entry, so the first stays kept in the slot, for the sweep to report;
    /// - one put in a build's slot in place of the build after loom checked the slot, which the update's exchange
    ///   carries to the name. Loom cannot tell it from a name taken after the exchange, and moving that one would undo
    ///   what a person did at their copy's name, so it stays at the name and is reported.
    pub fn foreign_at_home(&self) -> bool {
        self.foreign_home.iter().all(|(n, home)| {
            let at_home = self.names.at(*home) == Some(Entry::Foreign(*n));
            let name_retaken = *home == Place::Name && matches!(self.names.at(Place::Name), Some(Entry::Foreign(_)));
            let swapped_off = name_retaken && matches!(self.names.place_of(Entry::Foreign(*n)), Some(Place::Slot(_)));
            at_home || swapped_off || self.replaced_at_name(*n)
        })
    }

    /// Whether a foreign entry put in place of a build was carried to the name by the update's exchange.
    pub fn replaced_at_name(&self, n: Num) -> bool {
        self.replaced.contains(&n) && self.names.at(Place::Name) == Some(Entry::Foreign(n))
    }
}
