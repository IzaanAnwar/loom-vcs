//! The reclaim protocol's steps, and how the generation's holder writes. The rows, the proof and the start come from
//! the engine's own decisions.

use loom_vcs_core::lanes::decide::proof::{self, Evidence, Mounts, Proof};
use loom_vcs_core::lanes::decide::reclaim::{self, Here, Start};

use super::{FILES, Holder, Platform, R, ReclaimModel, State, WRITTEN, Weakening, boot};
use crate::ns::{Entry, Place};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    Observe,
    /// Renames the generation into `reclaim/`, never over anything, and flushes.
    RenameIn,
    Veto,
    Exclude {
        marked: bool,
    },
    Capture {
        marked: bool,
    },
    Prove,
    Mark,
    Unlink(usize),
    RemoveDir,
    RemoveEntry,
    RenameBack,
}

impl ReclaimModel {
    pub(super) fn step(&self, s: &mut State) {
        let at = s.process.expect("running");
        s.process = match at {
            Step::Observe => observe(s),
            Step::RenameIn => {
                s.names.rename(Place::Slot(R), Place::Reclaim(R));
                if self.weakening != Weakening::NoRenameFlush {
                    s.names.commit();
                }
                let moved = s.names.at(Place::Slot(R)) != Some(Entry::Gen(R));
                let moved = moved && s.names.at(Place::Reclaim(R)) == Some(Entry::Gen(R));
                (moved || self.weakening == Weakening::NoIdentityCheck).then_some(Step::Veto)
            }
            Step::Veto if s.holder == Some(Holder::Descriptors) => Some(Step::RenameBack),
            Step::Veto => Some(Step::Exclude { marked: false }),
            // Only leases exclude writers; a boot proof needs no exclusion, as every holder ended with its boot.
            Step::Exclude { marked } => {
                if self.platform == Platform::Lease && self.weakening != Weakening::NoExclusion {
                    s.excluded = Some(false);
                }
                Some(Step::Capture { marked })
            }
            Step::Capture { marked } => {
                if self.weakening != Weakening::NoFinalCapture {
                    capture(s, !marked);
                }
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
            // A directory a write made a file in again is not empty, so it is not removed.
            Step::RemoveDir if s.files.iter().any(Option::is_some) => {
                stop_excluding(s);
                None
            }
            Step::RemoveDir => {
                match s.names.at(Place::Reclaim(R)) {
                    Some(Entry::Gen(R)) => _ = s.names.remove(Place::Reclaim(R)),
                    Some(_) if self.weakening == Weakening::NoIdentityCheck => {
                        s.foreign_removed = s.names.remove(Place::Reclaim(R));
                    }
                    _ => {}
                }
                if self.weakening != Weakening::NoRemoveFence {
                    s.names.commit();
                }
                stop_excluding(s);
                Some(Step::RemoveEntry)
            }
            Step::RemoveEntry => {
                s.retired = None;
                None
            }
            Step::RenameBack => {
                s.names.rename(Place::Reclaim(R), Place::Slot(R));
                s.names.commit();
                stop_excluding(s);
                None
            }
        };
    }

    /// The step after the proof. A marked generation is never renamed back: when its proof fails, what remains stays
    /// in `reclaim/` for a later attempt.
    fn prove(&self, s: &mut State) -> Option<Step> {
        let mounts = match s.holder {
            Some(Holder::Mount) if self.weakening != Weakening::NoMountCheck => Mounts::Held,
            _ => Mounts::None,
        };
        let evidence = match self.platform {
            Platform::Boot => Evidence::Boot { retired: boot(s.retired_boot), current: boot(s.boot), mounts },
            Platform::Lease => {
                // A file another process holds open cannot be leased.
                let all_leased = s.holder != Some(Holder::Descriptors);
                Evidence::Lease { all_leased, broken: s.excluded == Some(true), mounts }
            }
        };
        let marked = s.retired.is_some_and(|(_, unlinking)| unlinking);
        match proof::judge(evidence) {
            Proof::Free if marked || self.weakening == Weakening::NoUnlinkingMark => Some(Step::Unlink(0)),
            Proof::Free => Some(Step::Mark),
            Proof::Held(_) | Proof::Unknown(_) if marked => {
                stop_excluding(s);
                None
            }
            Proof::Held(_) | Proof::Unknown(_) => Some(Step::RenameBack),
        }
    }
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
        Start::RemainsAfterMark => Some(Step::Exclude { marked: true }),
        Start::RemoveEntry | Start::Gone => Some(Step::RemoveEntry),
        Start::Refuse | Start::Blocked => None,
    }
}

/// Reads the generation's files and carries what changed since the last read into the change. An absent file is a
/// deletion only when `deletions` allows it.
pub(super) fn capture(s: &mut State, deletions: bool) {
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

/// Unlinks one file while writers are still excluded. A broken exclusion stops the unlink, and loom lets go, so a
/// waiting write lands; the generation stays marked in `reclaim/` for the next attempt.
fn unlink(s: &mut State, file: usize) -> Option<Step> {
    if s.excluded == Some(true) {
        stop_excluding(s);
        return None;
    }
    if let Some(value) = s.files[file] {
        s.lost |= !s.stored.contains(&(file, value));
    }
    s.files[file] = None;
    Some(if file + 1 < FILES { Step::Unlink(file + 1) } else { Step::RemoveDir })
}

/// Loom stops excluding writers, by letting go or by ending; a write that waited lands now.
pub(super) fn stop_excluding(s: &mut State) {
    s.excluded = None;
    if let Some(file) = s.waiting.take() {
        land(s, file);
    }
}

/// The holder writes a file. While loom excludes writers, the write breaks the exclusion and waits.
pub(super) fn write(s: &mut State, file: usize) {
    s.writes_left -= 1;
    if let Some(broken) = &mut s.excluded {
        *broken = true;
        s.waiting = Some(file);
        return;
    }
    land(s, file);
}

fn land(s: &mut State, file: usize) {
    let present = s.names.place_of(Entry::Gen(R)).is_some();
    match (s.holder, s.files[file]) {
        (Some(Holder::Mount), _) if !present => {}
        (Some(_), Some(_)) => s.files[file] = Some(WRITTEN),
        (Some(Holder::Descriptors), None) => s.lost = true,
        // Opened by path in a directory that still exists: the file is made again, and the directory is not removed.
        (Some(Holder::Unseen), None) if present => s.files[file] = Some(WRITTEN),
        _ => {}
    }
}
