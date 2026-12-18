//! The model of a retired generation's captures and reclaim, against a process that still holds it, kills and
//! reboots.
//!
//! The generation has two tracked files. A holder keeps either open descriptors (a process of the boot it retired in,
//! seen by the veto, gone after a reboot) or a mount made from its old path (which survives a reboot and that the veto
//! does not see). The holder may write once.
//!
//! Properties:
//! - `nothing lost`: no byte the holder wrote is unlinked or written into an unlinked file before the store has it
//!   (I9).
//! - `no false deletion`: the change never loses a file, because no one in the model deletes one (S68).
//! - `reclaimed`: an example the checker must find, so the properties are not met by never reclaiming.

use loom_vcs_core::lanes::decide::proof::{self, Evidence, Mounts, Proof};
use loom_vcs_core::lanes::decide::reclaim::{self, Here, Start};
use loom_vcs_core::lanes::ids::BootId;
use stateright::{Model, Property};

use crate::ns::{Entry, Names, Place};

/// The retired generation's number.
const R: u8 = 1;
const FILES: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Holder {
    Descriptors,
    Mount,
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
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
    Observe,
    RenameIn,
    Veto,
    Capture { deletions: bool },
    Prove,
    Mark,
    Unlink(usize),
    RemoveDir,
    RemoveEntry,
    RenameBack,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    names: Names,
    /// The generation's files; `None` once unlinked.
    files: [Option<u8>; FILES],
    /// The retired entry: the values loom last read, and the mark. `None` once removed.
    retired: Option<([Option<u8>; FILES], bool)>,
    /// The change's files.
    tree: [Option<u8>; FILES],
    /// Every (file, value) the store holds.
    stored: Vec<(usize, u8)>,
    boot: u8,
    holder: Option<Holder>,
    process: Option<Step>,
    attempts_left: u8,
    faults_left: u8,
    writes_left: u8,
    update_captures_left: u8,
    lost: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ReclaimModel {
    pub holder: Holder,
    pub weakening: Weakening,
    pub faults: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Attempt,
    Step,
    Kill,
    Reboot { kept: usize },
    Write { file: usize },
    Release,
    UpdateCapture,
}

impl Model for ReclaimModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![State {
            names: Names::with(&[(Place::Slot(R), Entry::Gen(R))]),
            files: [Some(0); FILES],
            retired: Some(([Some(0); FILES], false)),
            tree: [Some(0); FILES],
            stored: (0..FILES).map(|f| (f, 0)).collect(),
            boot: 1,
            holder: Some(self.holder),
            process: None,
            attempts_left: 2,
            faults_left: self.faults,
            writes_left: 1,
            update_captures_left: 1,
            lost: false,
        }]
    }

    fn actions(&self, s: &State, actions: &mut Vec<Action>) {
        match s.process {
            None if s.attempts_left > 0 && s.retired.is_some() => actions.push(Action::Attempt),
            Some(_) => actions.push(Action::Step),
            None => {}
        }
        if s.faults_left > 0 {
            if s.process.is_some() {
                actions.push(Action::Kill);
            }
            actions.extend((0..=s.names.uncommitted()).map(|kept| Action::Reboot { kept }));
        }
        if s.writes_left > 0 && s.holder.is_some() {
            actions.extend((0..FILES).map(|file| Action::Write { file }));
        }
        if s.holder == Some(Holder::Descriptors) {
            actions.push(Action::Release);
        }
        if s.update_captures_left > 0 && s.process.is_none() && s.retired.is_some() {
            actions.push(Action::UpdateCapture);
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut s = last.clone();
        match action {
            Action::Attempt => {
                s.attempts_left -= 1;
                s.process = Some(Step::Observe);
            }
            Action::Step => self.step(&mut s),
            Action::Kill => {
                s.faults_left -= 1;
                s.process = None;
            }
            Action::Reboot { kept } => {
                s.faults_left -= 1;
                s.process = None;
                s.names.cut(kept);
                s.boot += 1;
                s.holder = s.holder.filter(|h| *h == Holder::Mount);
            }
            Action::Write { file } => write(&mut s, file),
            Action::Release => s.holder = None,
            Action::UpdateCapture => {
                s.update_captures_left -= 1;
                let marked = s.retired.is_some_and(|(_, unlinking)| unlinking);
                capture(&mut s, !marked);
            }
        }
        Some(s)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("nothing lost", |_, s: &State| !s.lost),
            Property::always("no false deletion", |_, s: &State| s.tree.iter().all(Option::is_some)),
            Property::sometimes("reclaimed", |_, s: &State| s.retired.is_none() && s.files.iter().all(Option::is_none)),
        ]
    }
}

impl ReclaimModel {
    fn step(&self, s: &mut State) {
        let at = s.process.expect("running");
        let next = match at {
            Step::Observe => observe(s),
            Step::RenameIn => {
                s.names.rename(Place::Slot(R), Place::Reclaim(R));
                Some(Step::Veto)
            }
            Step::Veto if s.holder == Some(Holder::Descriptors) => Some(Step::RenameBack),
            Step::Veto if self.weakening == Weakening::NoFinalCapture => Some(Step::Prove),
            Step::Veto => Some(Step::Capture { deletions: true }),
            Step::Capture { deletions } => {
                capture(s, deletions);
                Some(Step::Prove)
            }
            Step::Prove => self.prove(s),
            Step::Mark => {
                if let Some((_, unlinking)) = s.retired.as_mut() {
                    *unlinking = true;
                }
                Some(Step::Unlink(0))
            }
            Step::Unlink(file) => unlink(s, file),
            Step::RemoveDir => {
                s.names.remove(Place::Reclaim(R));
                s.names.commit();
                Some(Step::RemoveEntry)
            }
            Step::RemoveEntry => {
                s.retired = None;
                None
            }
            Step::RenameBack => {
                s.names.rename(Place::Reclaim(R), Place::Slot(R));
                None
            }
        };
        s.process = next;
    }

    /// The step after the proof. A marked generation is never renamed back: when its proof fails, what remains stays
    /// in `reclaim/` for a later attempt.
    fn prove(&self, s: &State) -> Option<Step> {
        let mounts = match s.holder {
            Some(Holder::Mount) if self.weakening != Weakening::NoMountCheck => Mounts::Held,
            _ => Mounts::None,
        };
        let evidence = Evidence::Boot { retired: boot(1), current: boot(s.boot), mounts };
        let marked = s.retired.is_some_and(|(_, unlinking)| unlinking);
        match proof::judge(evidence) {
            Proof::Free if marked || self.weakening == Weakening::NoUnlinkingMark => Some(Step::Unlink(0)),
            Proof::Free => Some(Step::Mark),
            Proof::Held(_) | Proof::Unknown(_) if marked => None,
            Proof::Held(_) | Proof::Unknown(_) => Some(Step::RenameBack),
        }
    }
}

fn boot(n: u8) -> BootId {
    BootId([n; 16])
}

fn observe(s: &mut State) -> Option<Step> {
    let here = |place| match s.names.at(place) {
        None => Here::Absent,
        Some(Entry::Gen(R)) => Here::It,
        Some(_) => Here::Foreign,
    };
    let (_, unlinking) = s.retired?;
    let evidence = reclaim::Evidence { in_slot: here(Place::Slot(R)), in_reclaim: here(Place::Reclaim(R)), unlinking };
    match reclaim::start(evidence).0 {
        Start::FromSlot => Some(Step::RenameIn),
        Start::AtVeto => Some(Step::Veto),
        Start::RemainsAfterMark => Some(Step::Capture { deletions: false }),
        Start::RemoveEntry | Start::Gone => Some(Step::RemoveEntry),
        Start::Refuse => None,
    }
}

/// Reads the generation's files and carries what changed since the last read into the change. An absent file is a
/// deletion only when `deletions` allows it.
fn capture(s: &mut State, deletions: bool) {
    let Some((seen, unlinking)) = s.retired else { return };
    let mut now = seen;
    for f in 0..FILES {
        let read = s.files[f];
        if read == seen[f] || (read.is_none() && !deletions) {
            continue;
        }
        s.tree[f] = if s.tree[f] == seen[f] { read } else { s.tree[f] };
        now[f] = read;
        if let Some(value) = read {
            s.stored.push((f, value));
        }
    }
    s.retired = Some((now, unlinking));
}

fn unlink(s: &mut State, file: usize) -> Option<Step> {
    if let Some(value) = s.files[file] {
        s.lost |= !s.stored.contains(&(file, value));
    }
    s.files[file] = None;
    Some(if file + 1 < FILES { Step::Unlink(file + 1) } else { Step::RemoveDir })
}

fn write(s: &mut State, file: usize) {
    s.writes_left -= 1;
    let present = s.names.place_of(Entry::Gen(R)).is_some();
    match (s.holder, s.files[file]) {
        (Some(Holder::Descriptors), None) => s.lost = true,
        (Some(Holder::Descriptors), Some(_)) => s.files[file] = Some(2),
        (Some(Holder::Mount), Some(_)) if present => s.files[file] = Some(2),
        _ => {}
    }
}
