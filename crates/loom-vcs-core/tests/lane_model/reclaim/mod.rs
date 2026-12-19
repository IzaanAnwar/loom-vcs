//! The model of a generation's retirement and reclaim, against a process that holds it, kills, power cuts, reboots and
//! entries planted at its paths.
//!
//! The generation has two tracked files. While it is live a holder may take it, in whatever boot that is, and it then
//! retires in the current boot. A holder keeps open descriptors that the veto sees, or a directory the veto does not
//! see (another namespace) from which it opens files to write, or a mount made from its old path that survives reboots.
//! Processes end at a reboot; mounts do not. The platform proves a generation free either by its boot (it retired in
//! an earlier boot, and no mount exposes it) or by write leases, which exclude writers from the final capture through
//! the end of the unlink: a write while they are held breaks them and waits until loom lets go.
//!
//! Properties:
//! - `nothing lost`: no byte the holder wrote is unlinked or written into an unlinked file before the store has it
//!   (I9).
//! - `no false deletion`: the change never loses a file, because no one in the model deletes one (S68).
//! - `foreign kept`: an entry loom did not make is never removed (I7).
//! - `mount honoured`: no file is unlinked while a mount exposes the generation.
//! - `settles`: from every reachable state, once faults and writes stop and every process ends, a few more reclaims
//!   free the generation and leave nothing of it in the area, or keep it unmarked in its slot while a mount exposes it
//!   or a planted entry holds its reclaim path (L1).
//! - `reclaimed`: an example the checker must find, so the properties are not met by never reclaiming.

mod settle;
mod steps;

use loom_vcs_core::lanes::ids::BootId;
use stateright::{Model, Property};

use self::steps::Step;
use crate::ns::{Entry, Names, Place};

/// The generation's number.
const R: u8 = 1;
/// The number of the entry a process plants at one of the generation's paths.
const PLANTED: u8 = 9;
const FILES: usize = 2;
/// The value a holder writes.
const WRITTEN: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Holder {
    /// Open descriptors on its files: the veto sees them, and a write after an unlink lands in an unlinked file.
    Descriptors,
    /// Its directory, held where the veto cannot look; files are opened to write, through it, at each write.
    Unseen,
    /// A mount made from its old path: survives reboots, and the veto does not see it.
    Mount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Platform {
    Boot,
    Lease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Weakening {
    None,
    /// The reclaim unlinks without the final capture.
    NoFinalCapture,
    /// The reclaim unlinks without first marking the retired entry `unlinking`.
    NoUnlinkingMark,
    /// The boot proof does not look for mounts that expose the generation.
    NoMountCheck,
    /// The rename into `reclaim/` is not flushed before the mark, so a power cut can undo it under a durable mark.
    NoRenameFlush,
    /// The directory's removal is not flushed before the entry is removed, so a power cut can bring it back unnamed.
    NoRemoveFence,
    /// Writers are not excluded: the lease proof only looks at the moment it is asked.
    NoExclusion,
    /// The retired entry records the boot the generation was built in, not the boot it retired in.
    BootOfBuild,
    /// The reclaim goes on after its move into `reclaim/` without checking by identity that it moved, and removes
    /// whatever is at the reclaim path.
    NoIdentityCheck,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    names: Names,
    /// The generation's files; `None` once unlinked.
    files: [Option<u8>; FILES],
    live: bool,
    /// The retired entry: the values loom last read, and the mark. `None` before it retires and once removed.
    retired: Option<([Option<u8>; FILES], bool)>,
    retired_boot: u8,
    /// The change's files.
    tree: [Option<u8>; FILES],
    /// Every (file, value) the store holds.
    stored: Vec<(usize, u8)>,
    boot: u8,
    holder: Option<Holder>,
    /// While writers are excluded: whether a write broke the exclusion.
    excluded: Option<bool>,
    /// A write that waits for loom to stop excluding writers.
    waiting: Option<usize>,
    process: Option<Step>,
    faults_left: u8,
    writes_left: u8,
    plants_left: u8,
    window_captures_left: u8,
    lost: bool,
    foreign_removed: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ReclaimModel {
    pub holder: Holder,
    pub platform: Platform,
    pub weakening: Weakening,
    pub faults: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Take,
    Retire,
    Attempt,
    Step,
    Kill,
    Reboot { kept: usize },
    Write { file: usize },
    Release,
    Plant(Place),
    WindowCapture,
}

impl Model for ReclaimModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![State {
            names: Names::with(&[(Place::Name, Entry::Gen(R))]),
            files: [Some(0); FILES],
            live: true,
            retired: None,
            retired_boot: 0,
            tree: [Some(0); FILES],
            stored: (0..FILES).map(|f| (f, 0)).collect(),
            boot: 1,
            holder: None,
            excluded: None,
            waiting: None,
            process: None,
            faults_left: self.faults,
            writes_left: 1,
            plants_left: 1,
            window_captures_left: 1,
            lost: false,
            foreign_removed: false,
        }]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        if s.live {
            if s.holder.is_none() {
                actions.push(Action::Take);
            }
            actions.push(Action::Retire);
        }
        match s.process {
            Some(_) => actions.push(Action::Step),
            None if s.retired.is_some() => actions.push(Action::Attempt),
            None => {}
        }
        if s.faults_left > 0 {
            if s.process.is_some() {
                actions.push(Action::Kill);
            }
            actions.extend((0..=s.names.uncommitted()).map(|kept| Action::Reboot { kept }));
        }
        if s.writes_left > 0 && s.holder.is_some() && s.waiting.is_none() {
            actions.extend((0..FILES).map(|file| Action::Write { file }));
        }
        if matches!(s.holder, Some(Holder::Descriptors | Holder::Unseen)) && s.waiting.is_none() {
            actions.push(Action::Release);
        }
        if s.plants_left > 0 && !s.live {
            actions.extend([Action::Plant(Place::Slot(R)), Action::Plant(Place::Reclaim(R))]);
        }
        if s.window_captures_left > 0 && s.process.is_none() && s.retired.is_some() {
            actions.push(Action::WindowCapture);
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut s = last.clone();
        match action {
            Action::Take => s.holder = Some(self.holder),
            Action::Retire => self.retire(&mut s),
            Action::Attempt => s.process = Some(Step::Observe),
            Action::Step => self.step(&mut s),
            Action::Kill => {
                s.faults_left -= 1;
                s.process = None;
                steps::stop_excluding(&mut s);
            }
            Action::Reboot { kept } => {
                s.faults_left -= 1;
                s.process = None;
                s.names.cut(kept);
                s.boot += 1;
                s.holder = s.holder.filter(|h| *h == Holder::Mount);
                s.excluded = None;
                s.waiting = None;
            }
            Action::Write { file } => steps::write(&mut s, file),
            Action::Release => s.holder = None,
            Action::Plant(place) => {
                s.plants_left -= 1;
                s.names.make(place, Entry::Foreign(PLANTED));
                s.names.commit();
            }
            Action::WindowCapture => {
                s.window_captures_left -= 1;
                let marked = s.retired.is_some_and(|(_, unlinking)| unlinking);
                steps::capture(&mut s, !marked);
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("nothing lost", |_, s: &State| !s.lost),
            Property::always("no false deletion", |_, s: &State| s.tree.iter().all(Option::is_some)),
            Property::always("foreign kept", |_, s: &State| !s.foreign_removed),
            Property::always("mount honoured", |_, s: &State| {
                s.holder != Some(Holder::Mount) || s.files.iter().all(Option::is_some)
            }),
            Property::always("settles", |m: &Self, s: &State| m.settles(s)),
            Property::sometimes("reclaimed", |_, s: &State| {
                !s.live && s.retired.is_none() && s.files.iter().all(Option::is_none)
            }),
        ]
    }
}

impl ReclaimModel {
    /// The live generation leaves the name for its slot, captured, and retires in the current boot.
    fn retire(&self, s: &mut State) {
        s.live = false;
        s.names.rename(Place::Name, Place::Slot(R));
        s.names.commit();
        s.retired = Some(([Some(0); FILES], false));
        s.retired_boot = if self.weakening == Weakening::BootOfBuild { 1 } else { s.boot };
        steps::capture(s, true);
    }
}

fn boot(n: u8) -> BootId {
    BootId([n; 16])
}
