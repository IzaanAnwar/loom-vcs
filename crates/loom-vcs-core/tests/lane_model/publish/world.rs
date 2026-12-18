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

/// A retired generation: its tracked file as last read, and the slot it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RetiredAt {
    pub seen: u8,
    pub slot: Num,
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
    pub building: Num,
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
    /// The generation the writer's shell sits in.
    pub held: Option<Num>,
    pub writes_left: u8,
    pub faults_left: u8,
    pub takes_left: u8,
    pub plants_left: u8,
    pub chained: bool,
    pub foreign_home: BTreeMap<Num, Place>,
    pub foreign_removed: bool,
    pub took_name: bool,
}

impl World {
    /// The slots the lane names: each retired generation's, and the one a pending publish builds in or archives into.
    pub fn named_slots(&self, with_pending_build: bool) -> BTreeSet<Num> {
        let mut slots: BTreeSet<Num> = self.lane.retired.values().map(|r| r.slot).collect();
        if let Some(p) = &self.lane.pending {
            match p.kind {
                PendingKind::Archive => slots.extend(p.prior.map(|(g, _)| g)),
                _ if with_pending_build => slots.extend(p.next.map(|(g, _)| g)),
                _ => {}
            }
        }
        slots
    }

    pub fn foreign_at_home(&self) -> bool {
        self.foreign_home.iter().all(|(n, home)| self.names.at(*home) == Some(Entry::Foreign(*n)))
    }
}
