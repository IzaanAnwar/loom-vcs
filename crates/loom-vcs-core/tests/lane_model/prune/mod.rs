//! The model of a prune, one system call per step, against processes that write, swap, plant, mount and move
//! entries between any two of them, kills, power cuts, and lane operations that run while the walks do.
//!
//! The generation is a root with a file `a` and a directory `d` holding a file `c`; in the Writes scenario also an
//! ignored file `i`, which a prune saves to a backup, and a declared cache entry `k`, which it removes unread. A file
//! outside it can be swapped in, and an empty directory outside can be swapped with the root in the prune area. Each
//! file is read in two chunks, and timestamps tick coarsely: many events share one tick. A process can take hold of
//! the generation, which keeps it from a run that has not yet moved or read it, or not yet begun its walk.
//!
//! One run goes at a time: that is the prune lock, which the backend's lock gives. Lane operations act at every step,
//! even where the engine holds the copy lock and they would wait, so the properties hold without that lock; the
//! replay mode keeps them out of it, as the engine does.
//!
//! Properties:
//! - `nothing lost`: loom unlinks a file only if the bytes it holds were saved, to the change or to a backup, and no
//!   process holds it to write more, or it is a declared cache. The walk sets a saved file aside in a freeing area,
//!   after a record of the bytes it saved; a later run frees it only while no process holds it (the lease) and only
//!   with the recorded bytes, and backs up bytes that moved first. So a file swapped in or written to between the
//!   walk's check and its rename is saved too. A process the scan cannot see may hold `a` and write it through a
//!   mapping, which moves no stamp. An empty directory swapped with the root between its check and its removal is
//!   removed in its place, which loses a name and no bytes.
//! - `set aside with a record`: no entry of the freeing area is there without a record, unless a person removed the
//!   record by hand.
//! - `late writes reach the change`: a write a stamp shows, made after the capture read the file, keeps the file for
//!   the next capture, which saves it in the change, rather than reaching only a backup made as the file is freed. A
//!   write in the gap between the walk's check of the file and its rename into the freeing area is the exception: no
//!   check can follow the last one, so freeing backs that write up.
//! - `the change holds only versions a file really held`: every saved (file, bytes) is bytes that file held at some
//!   moment, never a read torn across a write nor one file's bytes under another's identity. A read torn across a write
//!   through a mapping the scan cannot see is the exception: no stamp shows it, and freeing backs up what the file then
//!   holds, so nothing is lost.
//! - `contained`: nothing on another mount is removed.
//! - `no false deletion`: no capture, by a prune or by a lane operation running beside it, records as deleted a file
//!   loom removed.
//! - `no capture undone`: a prune's read is saved only onto the capture it started from, so it never replaces bytes a
//!   lane operation saved after that.
//! - `record outlives generation`: a run reports the generation freed only once neither the slots, the prune area, nor
//!   a process that moved it out names its root, in memory or on disk; the one exception is the root swapped out in
//!   the stated residue. A generation reported missing may be moved back by whoever moved it; the area sweep then
//!   finds an entry no record names and backs it up.
//! - `foreign put back`: something a run moved out of the slot by mistake is moved back before the run ends, unless
//!   the slot was taken again meanwhile; then it stays in the prune area, reported.
//! - `stranded kept`: something foreign left in the prune area, by a move back the slot refused or by a run killed or
//!   cut after its move, is never unlinked: it stays there, and every later run lists it, or a power cut put it back.
//! - `settles`: once interference stops, a few more runs clear the record, or leave only what cannot be read or is on
//!   another mount, named in the report.
//! - examples the checker must find: a freed generation, and each way an entry is left or the residue is reached.

mod fs;
pub mod replay;
mod run;
mod settle;
mod world;

use std::collections::{BTreeMap, BTreeSet};

use loom_vcs_core::lanes::decide::prune::{Aside, Captured, Left, State as Recorded};
use stateright::{Model, Property};

use self::fs::{Bytes, Fs, Kind, Name, Obj};
pub use self::run::{Meet, Run};

/// A case the checker must reach.
macro_rules! witness {
    ($name:literal, $seen:expr) => {
        Property::sometimes($name, |_, s: &State| s.seen.contains(&$seen))
    };
}

pub const SLOTS: Obj = 0;
pub const PRUNE: Obj = 1;
pub const OUT: Obj = 2;
pub const ROOT: Obj = 3;
pub const A: Obj = 4;
pub const D: Obj = 5;
pub const C: Obj = 6;
/// A file outside the generation, which a swap moves in.
pub const F: Obj = 7;
/// The area's freeing directory, whose entries are named by the identity of what was set aside.
pub const FREEING: Obj = 8;

pub const SLOT: Name = 0;
/// A name some process plants at the top of the prune area.
pub const PLANTED: Name = 1;
pub const NAME_A: Name = 2;
pub const NAME_D: Name = 3;
pub const NAME_C: Name = 4;
/// A name some process plants inside the generation.
pub const NAME_P: Name = 5;
/// Where something is mounted inside the generation, and the file on that mount.
pub const NAME_M: Name = 6;
pub const NAME_MF: Name = 7;
/// Names outside: the file swapped in, where the generation is moved to, and a second name of `a`.
pub const NAME_X: Name = 8;
pub const NAME_G: Name = 9;
pub const NAME_H: Name = 10;
/// An ignored file that is not a cache, and a declared cache entry, at the top of the generation.
pub const NAME_I: Name = 11;
pub const NAME_K: Name = 12;
/// An empty directory outside, which a swap exchanges with the root in the prune area.
pub const NAME_E: Name = 13;
/// The first fresh name in the prune area; each run that moves the generation takes the next.
pub const FRESH: Name = 16;

/// What the last capture saved of `a` and `c`, and what they hold now: both were written since.
const SAVED: Bytes = (0, 0);
const UNSAVED: Bytes = (1, 1);
const FOREIGN: Bytes = (9, 9);
const WRITTEN: u8 = 20;
const PLANT: u8 = 40;

/// Where a file's bytes go when a capture saves it, by its path, as ignore rules decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Tracked, or untracked and not ignored: into the change.
    Change,
    /// Ignored and not a cache: into a backup.
    Ignored,
    /// A declared cache: removed unread.
    Cache,
}

pub fn class(name: Name) -> Class {
    match name {
        NAME_I => Class::Ignored,
        NAME_K => Class::Cache,
        _ => Class::Change,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scenario {
    /// Swaps, plants, a mount, a move out and a hard link.
    Names,
    /// Writes, ticks of the clock, a holder and lane operations.
    Writes,
    /// One power cut, and one write, plant or swap.
    Cut,
    /// `a` cannot be read.
    Unreadable,
}

/// A guard removed from the protocol, to show the guard is needed: the model must then find a counterexample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Weakening {
    None,
    /// The capture set takes a file's identity from the `statx` before opening it, not from its descriptor.
    IdentityFromStat,
    /// A read file is saved with no `fstat` after the read: no unstable or racy check.
    NoReadCheck,
    /// A file modified in the granule its read started in is saved.
    NoRacyRule,
    /// The delete walk removes a saved file even when its ctime moved since the capture.
    NoCtimeCheck,
    /// The delete walk removes everything on the same mount, saved or not.
    NoCaptureSet,
    /// Both walks cross into other mounts.
    NoContainment,
    /// The run goes on after its move without checking that it moved the generation.
    NoMoveCheck,
    /// A run that moved something foreign out of the slot leaves it in the prune area and only reports it.
    NoMoveBack,
    /// The backup takes only the ignored files a write stamped, so one carried in at the build is saved nowhere: a
    /// backup chosen by a rule of its own, beside the capture set's, can miss a file. The walk's check of what the
    /// commit saved still leaves that file.
    CarriedNotBackedUp,
    /// As `CarriedNotBackedUp`, and the walk removes a saved file whatever the commit saved holds.
    NoHeldCheck,
    /// A run removes every prune-area entry no record names, as if loom had left it there.
    ClearsPruneArea,
    /// The slots and the prune area are not flushed after the move.
    NoMoveFence,
    /// The prune area is not flushed after the root is removed.
    NoRootFence,
    /// A run that resumes after removal began captures as if nothing was removed.
    WholeAfterRemovalBegan,
    /// A lane operation captures the generation as if nothing was removed, whatever the record's state.
    LaneCaptureIgnoresState,
    /// A lane operation picks its mode from the state it read first, and does not check it again when it saves.
    NoLaneSaveCheck,
    /// A prune saves its read without checking that the record still holds the capture the read started from.
    NoCommitCheck,
    /// Freeing reads a set-aside file as unused whatever holds it: no lease.
    FreeWithoutLease,
    /// Freeing frees a set-aside file without comparing its bytes with the record.
    FreeOnContentMismatch,
    /// Freeing frees an entry no record names.
    FreeWithNoRecord,
    /// The walk records what it saved only after it set the files aside.
    SetAsideBeforeRecordFlushed,
    /// Freeing drops freed entries from the record before their unlinks are on disk.
    RecordBeforeFreeingSync,
    /// A run frees, and sets aside, on a volume another machine can write, as if a lease or scan reached its writers.
    FreeOnSharedVolume,
}

#[derive(Clone, Copy, Debug)]
pub struct PruneModel {
    pub scenario: Scenario,
    pub weakening: Weakening,
    /// Only what this backend can do, where it can do it, so a path can be replayed through the engine over it:
    /// events between two of the engine's steps or at one of the backend's hooks, a lane capture whole and only where
    /// the engine does not hold the copy lock, and kills but no power cuts.
    pub replay: Option<Backend>,
}

/// The backend a path is replayed through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// A clock that every write moves on, as the backend's stamps do, and no granule.
    Memory,
    /// The machine's clock, which a read compares stamps with to a granule, and which the replay moves only between
    /// two of the engine's steps.
    Directory,
}

/// Places a swap exchanges with the file outside.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Spot {
    Slot,
    A,
    D,
    C,
    /// The root's entry in the prune area, exchanged with the empty directory outside.
    Root,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Attempt,
    Step,
    LaneStep,
    Kill,
    Cut {
        kept_on_disk: u8,
    },
    Tick,
    Swap(Spot),
    Plant,
    PlantInPrune,
    Mount,
    MoveOut,
    HardLink,
    Write(Name),
    /// A process takes hold of the generation: a descriptor, a working directory.
    Acquire,
    LaneCapture,
    /// A process the holder scan cannot see maps `a` writable, then writes through the mapping, which moves no stamp,
    /// and later ends.
    AcquireHidden,
    HiddenWrite,
    Release,
    /// A person removes the freeing area's record by hand.
    LoseRecord,
    /// This machine begins to export the volume, between two runs.
    Share,
    /// A process on another machine opens `a` through the share and writes it without moving a stamp, which no lease
    /// or scan on this machine sees.
    OtherKernelWrite,
}

/// What a run ended with, as its report says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    Freed,
    /// Entries were left; `lasting` when every one is left for a reason that holds until a person acts.
    Partial {
        lasting: bool,
    },
    Kept(Kept),
    Missing,
}

/// Why a run kept the generation, as the engine's report names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kept {
    Held,
    /// It was not in its slot when the run moved it.
    Moved,
    /// Another process moved it out of the prune area during the run.
    MovedOut,
    /// Something else was in its slot.
    IdentityMismatch,
    CapturedMeanwhile,
    /// Nothing proves a file unused on the volume.
    Unproven,
}

/// Cases the checker must reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Seen {
    ResidueSwap,
    /// A file written between the walk's check and its rename, which freeing then backs up.
    ResidueWrite,
    /// Freeing unlinked a set-aside file, kept one whose lease was refused, and backed up one whose bytes moved.
    AsideFreed,
    AsideInUse,
    AsideBackedUp,
    /// An empty directory swapped with the root after its check was removed in its place.
    ResidueRootSwap,
    IgnoredBackedUp,
    /// An ignored file no write stamped since the build carried it in was backed up.
    CarriedBackedUp,
    CacheRemoved,
    /// A run found the generation held before moving or reading it, or before its walk, and kept it.
    HeldKept,
    Left(LeftKind),
    MovedBack,
    StrandedReported,
    /// A run was killed or cut between moving something foreign and moving it back, and a later run listed it.
    StrandedByKillListed,
    PlantSaved,
    Missing,
    LaneCaptureDuringWalk,
    /// A lane operation saved a capture during a prune's read, and the prune saved nothing.
    CapturedMeanwhile,
    /// A run found removal already begun.
    Resumed,
    /// A run found the generation in the prune area with nothing recorded since a run stopped after moving it there.
    FoundMoved,
    /// Another process moved the generation out of the prune area during a run, which kept it.
    MovedOutKept,
    /// A run on a volume another machine can write kept the generation whole.
    UnprovenKept,
    /// An entry set aside while the volume was local was kept once it was exported.
    AsideUnproven,
}

/// `Left` without its payloads, for witnesses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LeftKind {
    UnknownIdentity,
    Unreadable,
    Unstable,
    Racy,
    ChangedAfterCapture,
    NotSaved,
    OtherMount,
    SwappedBeforeOpen,
    NotEmpty,
    Other,
}

impl From<Left> for LeftKind {
    fn from(left: Left) -> Self {
        match left {
            Left::UnknownIdentity => Self::UnknownIdentity,
            Left::Unreadable => Self::Unreadable,
            Left::Unstable => Self::Unstable,
            Left::Racy => Self::Racy,
            Left::ChangedAfterCapture => Self::ChangedAfterCapture,
            Left::NotSaved => Self::NotSaved,
            Left::OtherMount => Self::OtherMount,
            Left::SwappedBeforeOpen => Self::SwappedBeforeOpen,
            Left::NotEmpty => Self::NotEmpty,
            Left::Denied { .. }
            | Left::Busy
            | Left::DescriptorLimit
            | Left::InUse
            | Left::HoldersUnknown
            | Left::Unproven => Self::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    fs: Fs,
    /// The coarse clock: every timestamp is a tick.
    clock: u8,
    /// The durable record: `None` once cleared.
    record: Option<Recorded>,
    /// Every (file, bytes) a saved capture holds, in the change or a backup.
    stored: BTreeSet<(Obj, Bytes)>,
    /// The bytes of the ignored file each backup holds, oldest first.
    backups: Vec<Bytes>,
    /// Whether a process holds the generation.
    held: bool,
    /// The paths the change holds.
    tree: BTreeSet<Name>,
    /// The bytes the change holds at each path, and the save that wrote them.
    change: BTreeMap<Name, (Bytes, u8)>,
    /// The record's last capture: how many saves there were.
    last_capture: u8,
    run: Option<Run>,
    lane: Option<world::LaneCapture>,
    /// Runs started, which is also how many fresh names were taken.
    runs: u8,
    events_left: u8,
    ticks_left: u8,
    cuts_left: u8,
    kills_left: u8,
    writes: u8,
    last: Option<Outcome>,
    /// What the last run that ended left, by name (`None` for the root) and why. Kept in the replay mode only, where
    /// the engine's report is compared with it, so the full checks do not tell states apart by it.
    last_left: BTreeSet<(Option<Name>, LeftKind)>,
    removed_by_loom: BTreeSet<Name>,
    /// Something foreign the running run moved into the prune area and has not yet moved back or left there.
    misplaced: Option<Obj>,
    /// Foreign entries left in the prune area, and whether a kill or cut left each, not a refused move back.
    stranded: BTreeMap<Obj, bool>,
    lost: bool,
    uncontained: bool,
    false_deletion: bool,
    /// A prune saved bytes over newer ones a lane operation saved during its read.
    undone: bool,
    seen: BTreeSet<Seen>,
    /// What the freeing area's record says of each entry, by its name there, written durably.
    records: BTreeMap<Name, Aside<Bytes>>,
    /// A process the scan cannot see holds `a` to write it, and whether one ever did.
    hidden: bool,
    hidden_used: bool,
    /// A person removed the record by hand.
    record_lost: bool,
    /// This machine exports the volume, so another machine can write it.
    shared: bool,
    /// A process on another machine holds `a` to write it.
    remote: bool,
    /// Visible writes, which move a stamp: (file, bytes).
    visible: BTreeSet<(Obj, Bytes)>,
    /// Every (file, bytes) a file ever held, with the versions saved before the model starts.
    versions: BTreeSet<(Obj, Bytes)>,
    /// The values written through the mapping the scan cannot see.
    hidden_writes: BTreeSet<u8>,
    /// Files written between the walk's check and their rename.
    in_gap: BTreeSet<Obj>,
    /// A write a stamp showed, made after the capture, reached only a backup of the freeing area, not the change.
    detoured: bool,
}

const RUNS: u8 = 3;

impl PruneModel {
    fn bounds(&self) -> (u8, u8, u8, u8) {
        // (events, ticks, cuts, kills)
        let (events, ticks, cuts, kills) = match self.scenario {
            Scenario::Names => (2, 1, 0, 1),
            Scenario::Writes => (2, 2, 0, 0),
            Scenario::Cut => (1, 1, 1, 1),
            Scenario::Unreadable => (1, 1, 0, 0),
        };
        match self.replay {
            None => (events, ticks, cuts, kills),
            Some(Backend::Memory) => (events, 0, 0, kills),
            Some(Backend::Directory) => (events, ticks, 0, kills),
        }
    }

    /// Whether every write moves the clock on and a read sees a write by its stamp alone, as the memory backend's
    /// stamps are.
    pub(super) fn stamps_count_writes(&self) -> bool {
        self.replay == Some(Backend::Memory)
    }

    fn initial(&self) -> State {
        let mut fs = Fs::new();
        let file = |bytes| Kind::File { bytes, ctime: 0, readable: true };
        for (expected, kind) in [
            (SLOTS, Kind::Dir { mount: false }),
            (PRUNE, Kind::Dir { mount: false }),
            (OUT, Kind::Dir { mount: false }),
            (ROOT, Kind::Dir { mount: false }),
            (A, Kind::File { bytes: UNSAVED, ctime: 0, readable: self.scenario != Scenario::Unreadable }),
            (D, Kind::Dir { mount: false }),
            (C, file(UNSAVED)),
            (F, file(FOREIGN)),
            (FREEING, Kind::Dir { mount: false }),
        ] {
            assert_eq!(fs.make(kind), expected);
        }
        for (dir, name, obj) in
            [(SLOTS, SLOT, ROOT), (ROOT, NAME_A, A), (ROOT, NAME_D, D), (D, NAME_C, C), (OUT, NAME_X, F)]
        {
            fs.link(dir, name, obj);
        }
        match self.scenario {
            Scenario::Writes => {
                for name in [NAME_I, NAME_K] {
                    let obj = fs.make(file(UNSAVED));
                    fs.link(ROOT, name, obj);
                }
            }
            Scenario::Names => {
                let empty = fs.make(Kind::Dir { mount: false });
                fs.link(OUT, NAME_E, empty);
            }
            Scenario::Cut | Scenario::Unreadable => {}
        }
        for dir in [SLOTS, PRUNE, OUT, ROOT, D, FREEING] {
            fs.fsync(dir);
        }
        let (events_left, ticks_left, cuts_left, kills_left) = self.bounds();
        let versions = [(A, SAVED), (C, SAVED)].into_iter().chain(fs.files()).collect();
        State {
            fs,
            clock: 1,
            record: Some(Recorded::Retired),
            stored: [(A, SAVED), (C, SAVED)].into_iter().collect(),
            backups: vec![],
            held: false,
            tree: [NAME_A, NAME_C].into_iter().collect(),
            change: [(NAME_A, (SAVED, 0)), (NAME_C, (SAVED, 0))].into_iter().collect(),
            last_capture: 0,
            run: None,
            lane: None,
            runs: 0,
            events_left,
            ticks_left,
            cuts_left,
            kills_left,
            writes: 0,
            last: None,
            last_left: BTreeSet::new(),
            removed_by_loom: BTreeSet::new(),
            misplaced: None,
            stranded: BTreeMap::new(),
            lost: false,
            uncontained: false,
            false_deletion: false,
            undone: false,
            seen: BTreeSet::new(),
            records: BTreeMap::new(),
            hidden: false,
            hidden_used: false,
            record_lost: false,
            shared: false,
            remote: false,
            visible: BTreeSet::new(),
            versions,
            hidden_writes: BTreeSet::new(),
            in_gap: BTreeSet::new(),
            detoured: false,
        }
    }

    fn events(&self, s: &State, actions: &mut Vec<Action>) {
        let from = actions.len();
        match self.scenario {
            Scenario::Names => {
                actions.extend([Spot::Slot, Spot::A, Spot::D, Spot::C, Spot::Root].map(Action::Swap));
                actions.extend([Action::Plant, Action::PlantInPrune, Action::Mount, Action::MoveOut, Action::HardLink]);
            }
            Scenario::Writes => {
                actions.extend([Action::Write(NAME_A), Action::Write(NAME_C), Action::Write(NAME_I), Action::Acquire]);
                if s.record.is_some() && s.lane.is_none() {
                    actions.push(Action::LaneCapture);
                }
                if s.hidden {
                    actions.push(Action::HiddenWrite);
                }
                // It opens `a` by its path in the generation, or writes the file it already holds.
                if s.shared && (s.remote || s.fs.at(ROOT, NAME_A) == Some(A)) {
                    actions.push(Action::OtherKernelWrite);
                }
                if !s.records.is_empty() {
                    actions.push(Action::LoseRecord);
                }
            }
            Scenario::Cut => actions.extend([Action::Write(NAME_A), Action::Plant, Action::Swap(Spot::A)]),
            Scenario::Unreadable => actions.extend([Action::Write(NAME_C), Action::Plant]),
        }
        if let Some(backend) = self.replay {
            let meet = s.run.as_ref().map_or(Meet::Between { copy_locked: false }, Run::meet);
            let events: Vec<Action> =
                actions.drain(from..).filter(|event| replayable(s, *event, meet, backend)).collect();
            actions.extend(events);
        }
    }
}

impl Model for PruneModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![self.initial()]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        // A run with no generation left only frees what earlier runs set aside, which the replay's engine, standing at
        // a generation's first step, has no counterpart for.
        let set_aside = self.replay.is_none() && waiting(s);
        match s.run {
            Some(_) => actions.push(Action::Step),
            None if (s.record.is_some() || set_aside) && s.runs < RUNS => actions.push(Action::Attempt),
            None => {}
        }
        // Holding and ending are not counted as events: a holder that never writes is just a holder.
        if self.scenario == Scenario::Writes && self.replay.is_none() {
            // It opens `a` by its path in the generation: nothing reaches a file once it is set aside.
            if !s.hidden_used && s.fs.at(ROOT, NAME_A) == Some(A) {
                actions.push(Action::AcquireHidden);
            }
            if s.hidden {
                actions.push(Action::Release);
            }
            // Each run reads whether the volume is exported as it starts, so an export that begins between runs is
            // the change of reach a run can meet.
            if !s.shared && s.run.is_none() {
                actions.push(Action::Share);
            }
        }
        if s.lane.is_some() {
            actions.push(Action::LaneStep);
        }
        if s.events_left > 0 {
            self.events(s, actions);
        }
        let meet = s.run.as_ref().map(Run::meet);
        let between = meet.is_none_or(|meet| matches!(meet, Meet::Between { .. }));
        if s.ticks_left > 0 && (self.replay.is_none() || between) {
            actions.push(Action::Tick);
        }
        // Real directories stop a run at a named point inside its move, as a kill there does.
        let inside_move = self.replay == Some(Backend::Directory) && meet == Some(Meet::Moved);
        if s.kills_left > 0 && s.run.is_some() && (self.replay.is_none() || between || inside_move) {
            actions.push(Action::Kill);
        }
        if s.cuts_left > 0 {
            let unflushed = s.fs.unflushed().len();
            actions.extend((0..1u8 << unflushed).map(|kept_on_disk| Action::Cut { kept_on_disk }));
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut s = last.clone();
        match action {
            Action::Attempt => {
                s.runs += 1;
                s.run = Some(Run::start(s.shared));
            }
            Action::Step => self.step(&mut s),
            Action::LaneStep => world::lane_step(&mut s, self.weakening),
            Action::Kill => {
                s.kills_left -= 1;
                s.run = None;
                run::strand(&mut s, true);
            }
            Action::Cut { kept_on_disk } => {
                s.cuts_left -= 1;
                s.run = None;
                if !s.fs.cut(kept_on_disk) {
                    return None;
                }
                run::strand(&mut s, true);
            }
            // As time passes the kernel writes dirty directories back. Only the freeing area's writeback is one a
            // property depends on: an entry on disk whose unlink is not.
            Action::Tick => {
                s.ticks_left -= 1;
                s.clock += 1;
                s.fs.fsync(FREEING);
            }
            Action::AcquireHidden => (s.hidden, s.hidden_used) = (true, true),
            Action::Release => s.hidden = false,
            Action::Share => s.shared = true,
            event => {
                s.events_left -= 1;
                if !world::act(&mut s, event, self) {
                    return None;
                }
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        let mut properties = vec![
            Property::always("nothing lost", |_, s: &State| !s.lost),
            Property::always("contained", |_, s: &State| !s.uncontained),
            Property::always("no false deletion", |_, s: &State| !s.false_deletion),
            Property::always("no capture undone", |_, s: &State| !s.undone),
            Property::always("record outlives generation", |_, s: &State| {
                let moved_out = s.fs.named_anywhere_in(OUT, ROOT) && s.fs.at(OUT, NAME_E) != Some(ROOT);
                s.last != Some(Outcome::Freed)
                    || !(s.fs.named_anywhere_in(SLOTS, ROOT) || s.fs.named_anywhere_in(PRUNE, ROOT) || moved_out)
            }),
            Property::always("foreign put back", |_, s: &State| s.run.is_some() || s.misplaced.is_none()),
            // Checked on the names as they are now, so an unlink that is not yet flushed breaks it too.
            Property::always("stranded kept", |_, s: &State| {
                s.stranded.keys().all(|&obj| s.fs.name_of(PRUNE, obj).is_some() || s.fs.at(SLOTS, SLOT) == Some(obj))
            }),
            Property::always("settles", |m: &Self, s: &State| m.settles(s)),
            Property::always("set aside with a record", |_, s: &State| {
                s.record_lost || s.fs.list(FREEING).iter().all(|name| s.records.contains_key(name))
            }),
            Property::always("late writes reach the change", |_, s: &State| !s.detoured),
            Property::always("the change holds only versions a file really held", |_, s: &State| {
                let hidden =
                    |(first, second): Bytes| s.hidden_writes.contains(&first) || s.hidden_writes.contains(&second);
                s.stored.iter().all(|(obj, bytes)| s.versions.contains(&(*obj, *bytes)) || hidden(*bytes))
            }),
        ];
        if self.scenario != Scenario::Unreadable {
            properties.push(Property::sometimes("freed", |_, s: &State| s.last == Some(Outcome::Freed)));
        }
        properties.extend(self.witnesses());
        properties
    }
}

impl PruneModel {
    /// Takes the run's own steps from the path's last state until it stands between two of the engine's steps: a path
    /// ends where a property first holds, which may be inside one, where a replay compares nothing.
    pub fn run_to_a_step_boundary(&self, path: &mut Vec<(State, Option<Action>)>) {
        loop {
            let (last, _) = path.last().expect("a path has a first state");
            if last.run.as_ref().is_none_or(|run| matches!(run.meet(), Meet::Between { .. })) {
                return;
            }
            let next = self.next_state(last, Action::Step).expect("a run can always take its next step");
            path.last_mut().expect("the last state").1 = Some(Action::Step);
            path.push((next, None));
        }
    }

    /// The cases each scenario must reach, so its properties are not met by never reaching them.
    fn witnesses(&self) -> Vec<Property<Self>> {
        use LeftKind as L;
        match self.scenario {
            Scenario::Names => vec![
                witness!("swap in the gap", Seen::ResidueSwap),
                witness!("root swap in the gap", Seen::ResidueRootSwap),
                witness!("not empty left", Seen::Left(L::NotEmpty)),
                witness!("stranded reported", Seen::StrandedReported),
                witness!("stranded by a kill listed", Seen::StrandedByKillListed),
                witness!("unknown identity left", Seen::Left(L::UnknownIdentity)),
                witness!("other mount left", Seen::Left(L::OtherMount)),
                witness!("swapped before open left", Seen::Left(L::SwappedBeforeOpen)),
                witness!("moved back", Seen::MovedBack),
                witness!("plant saved", Seen::PlantSaved),
                witness!("missing", Seen::Missing),
                witness!("generation stranded by a kill", Seen::FoundMoved),
                witness!("moved out kept", Seen::MovedOutKept),
            ],
            Scenario::Writes if self.weakening == Weakening::CarriedNotBackedUp => {
                vec![witness!("not saved left", Seen::Left(L::NotSaved))]
            }
            Scenario::Writes => vec![
                witness!("write in the gap", Seen::ResidueWrite),
                witness!("set aside freed", Seen::AsideFreed),
                witness!("set aside kept in use", Seen::AsideInUse),
                witness!("set aside backed up", Seen::AsideBackedUp),
                witness!("ignored backed up", Seen::IgnoredBackedUp),
                witness!("carried backed up", Seen::CarriedBackedUp),
                witness!("cache removed", Seen::CacheRemoved),
                witness!("held kept", Seen::HeldKept),
                witness!("unstable left", Seen::Left(L::Unstable)),
                witness!("racy left", Seen::Left(L::Racy)),
                witness!("changed after capture left", Seen::Left(L::ChangedAfterCapture)),
                witness!("lane capture during walk", Seen::LaneCaptureDuringWalk),
                witness!("captured meanwhile", Seen::CapturedMeanwhile),
                witness!("kept where nothing proves it unused", Seen::UnprovenKept),
                witness!("set aside kept once shared", Seen::AsideUnproven),
            ],
            Scenario::Cut => vec![witness!("resumed after removal began", Seen::Resumed)],
            Scenario::Unreadable => vec![witness!("unreadable left", Seen::Left(L::Unreadable))],
        }
    }
}

/// Whether `backend` can do `event` where the replayed engine is: between two steps, directly, except a lane operation
/// while the engine holds the copy lock; at a file's read, a write to that file; before the root is looked for, a write
/// or a plant. Both name a slot's entry by the slot, so of the swaps at the slot only the generation's own has a
/// counterpart, and neither makes a mount or a second name. Real directories also swap a file outside with one in the
/// generation between the walk's check of that file and its unlink, and an empty directory with the root between the
/// root's check and its removal; the memory backend names files by path alone, so it swaps none. A rename there moves
/// the moved file's ctime, which the model's swap keeps, so only a file that is unlinked right after is swapped.
fn replayable(s: &State, event: Action, meet: Meet, backend: Backend) -> bool {
    let on_disk = backend == Backend::Directory;
    match meet {
        Meet::Between { copy_locked } => match event {
            Action::LaneCapture => !copy_locked,
            Action::Swap(Spot::Slot) => s.fs.at(SLOTS, SLOT) == Some(ROOT),
            Action::Swap(_) | Action::Mount | Action::HardLink => false,
            Action::HiddenWrite | Action::LoseRecord | Action::OtherKernelWrite => false,
            _ => true,
        },
        Meet::Read(name) => event == Action::Write(name),
        Meet::FindRoot => matches!(event, Action::Write(_) | Action::Plant),
        Meet::Unlink(name) => {
            let swap = matches!((name, event), (NAME_A, Action::Swap(Spot::A)) | (NAME_C, Action::Swap(Spot::C)));
            on_disk && (event == Action::Write(name) || swap)
        }
        Meet::RmdirRoot => on_disk && event == Action::Swap(Spot::Root),
        Meet::Moved | Meet::Inside => false,
    }
}

/// Whether the freeing area holds an entry a run may still free or back up: one backed up for want of a record waits
/// for a person.
fn waiting(s: &State) -> bool {
    s.fs.list(FREEING).iter().any(|name| s.records.get(name) != Some(&Aside::BackedUp))
}

/// The capture set's entry for a file as `admit` judged it, with the bytes the read saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Saved {
    pub captured: Captured,
    pub bytes: Option<Bytes>,
    pub name: Name,
}

pub type CaptureSet = BTreeMap<Obj, Saved>;
