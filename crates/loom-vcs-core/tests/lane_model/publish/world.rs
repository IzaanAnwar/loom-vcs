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
    pub retired: BTreeMap<Num, u8>,
    /// The change's tracked file.
    pub tree: u8,
    pub obstruction: Option<Obstruction>,
    pub build_log: BTreeSet<Num>,
    pub foreign_found: BTreeSet<Place>,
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
    /// Every generation a lane names: live, pending, or retired.
    pub fn named(&self, with_pending_next: bool) -> BTreeSet<Num> {
        let mut named: BTreeSet<Num> = self.lane.retired.keys().copied().collect();
        named.extend(self.lane.live.map(|(g, _)| g));
        if let Some(p) = &self.lane.pending {
            named.extend(p.prior.map(|(g, _)| g));
            if with_pending_next {
                named.extend(p.next.map(|(g, _)| g));
            }
        }
        named
    }

    pub fn foreign_at_home(&self) -> bool {
        self.foreign_home.iter().all(|(n, home)| self.names.at(*home) == Some(Entry::Foreign(*n)))
    }
}
