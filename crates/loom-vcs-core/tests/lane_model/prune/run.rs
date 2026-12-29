//! A prune run, one system call or one durable commit per step, deciding with the engine's own functions.

use std::collections::BTreeSet;

use loom_vcs_core::lanes::decide::prune::{
    self, Aside, AsideFound, Capture, Captured, Free, Held, Holding, Left, Location, Met, Next, Read, Stat,
    State as Recorded,
};
use loom_vcs_core::lanes::engine::PruneStep;

use super::fs::{Bytes, Kind, Name, Obj};
use super::{
    A, CaptureSet, Class, FREEING, FRESH, Kept, LeftKind, Outcome, PRUNE, PruneModel, ROOT, SLOT, SLOTS, Saved, Seen,
    State, Weakening, class,
};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Run {
    step: Step,
    /// The prune area's name for the generation, once it was found there or moved there.
    at: Option<Name>,
    mode: Capture,
    /// The record's last capture when the run looked: the capture its read is saved onto.
    since: u8,
    capture: CaptureSet,
    /// Every (file, bytes as read) this run's commit saved, in the change or the backup: the walk removes a file only
    /// while its read is here, or a cache's.
    kept: BTreeSet<(Obj, Bytes)>,
    /// Every name the capture found, saved or left: none of them is a deletion.
    met: BTreeSet<Name>,
    stack: Vec<Frame>,
    /// Whether the delete walk left anything, and whether every reason lasts until a person acts.
    left: Option<bool>,
    /// What the walk left, by name (`None` for the root) and why, for the report.
    left_by: BTreeSet<(Option<Name>, LeftKind)>,
    /// The freeing area's entries this run has still to look at.
    freeing: Vec<Name>,
    /// The volume read as one another machine can write when the run started: nothing proves a file unused.
    unproven: bool,
}

/// A directory the walk is in: the names its full listing read that are still to be handled, and where it is named.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Frame {
    dir: Obj,
    names: Vec<Name>,
    parent: Option<(Obj, Name)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
    FreeList,
    FreeNext,
    Lease { name: Name },
    ReadAside { name: Name, obj: Obj, unused: bool },
    FreeAside { name: Name, obj: Obj },
    RewriteRecord,
    Locate,
    Move,
    CheckMove { name: Name },
    MoveBack { name: Name },
    FenceSlots,
    FencePrune,
    List { delete: bool },
    CaptureNext,
    CaptureOpenDir { dir: Obj, name: Name, seen: Obj },
    OpenFile { dir: Obj, name: Name, before: Stat<Obj> },
    ReadFirst { name: Name, before: Stat<Obj>, fd: Obj, opened: Stat<Obj>, started: u8 },
    ReadSecond { name: Name, before: Stat<Obj>, fd: Obj, opened: Stat<Obj>, started: u8, first: u8 },
    StatAfter { name: Name, before: Stat<Obj>, fd: Obj, opened: Stat<Obj>, started: u8, bytes: Bytes },
    CommitRemoving,
    DeleteNext,
    RecordAside,
    DeleteOpenDir { dir: Obj, name: Name, seen: Obj },
    SetAside { dir: Obj, name: Name, seen: Obj, ctime: u8 },
    Unlink { dir: Obj, name: Name, seen: Obj, ctime: u8 },
    Rmdir { dir: Obj, name: Name },
    CommitRootRemoving,
    CheckRoot,
    RemoveRoot { name: Name },
    FenceBeforeClear { slots: bool, outcome: Outcome },
    Clear(Outcome),
}

/// Where the engine over a backend meets the model's run: between two of the engine's steps, where another process
/// acts directly, or inside one, at a hook of the backend, or nowhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Meet {
    Between {
        copy_locked: bool,
    },
    /// The capture's read of the file at the name is done and its stat after the read is not yet taken.
    Read(Name),
    /// The record says `RootRemoving` and the root is not yet looked for.
    FindRoot,
    /// Something was moved from the slot into the prune area and is not yet checked.
    Moved,
    /// The walk checked the file at the name and has not yet unlinked it.
    Unlink(Name),
    /// The root was found at its name in the prune area and is not yet removed.
    RmdirRoot,
    Inside,
}

impl Run {
    /// The engine's step this step is part of.
    pub fn engine_step(&self) -> PruneStep {
        match self.step {
            // The engine frees what earlier runs set aside as it starts, before the generation's first step.
            Step::FreeList
            | Step::FreeNext
            | Step::Lease { .. }
            | Step::ReadAside { .. }
            | Step::FreeAside { .. }
            | Step::RewriteRecord
            | Step::Locate => PruneStep::Look,
            Step::Move | Step::CheckMove { .. } | Step::MoveBack { .. } => PruneStep::Move,
            Step::FenceSlots | Step::FencePrune | Step::FenceBeforeClear { slots: true, .. } => PruneStep::Fence,
            Step::List { delete: false }
            | Step::CaptureNext
            | Step::CaptureOpenDir { .. }
            | Step::OpenFile { .. }
            | Step::ReadFirst { .. }
            | Step::ReadSecond { .. }
            | Step::StatAfter { .. } => PruneStep::Capture,
            Step::CommitRemoving => PruneStep::Commit,
            Step::List { delete: true }
            | Step::RecordAside
            | Step::DeleteNext
            | Step::DeleteOpenDir { .. }
            | Step::SetAside { .. }
            | Step::Unlink { .. }
            | Step::Rmdir { .. } => PruneStep::Remove,
            Step::CommitRootRemoving | Step::CheckRoot | Step::RemoveRoot { .. } => PruneStep::RemoveRoot,
            // The memory backend's fences do nothing, so the last fence counts as the clear's.
            Step::FenceBeforeClear { slots: false, .. } | Step::Clear(_) => PruneStep::Clear,
        }
    }

    /// The system call the run takes next, for a report.
    pub fn next_call(&self) -> String {
        format!("{:?}", self.step)
    }

    pub fn meet(&self) -> Meet {
        match self.step {
            Step::Locate | Step::List { .. } | Step::CommitRemoving | Step::CommitRootRemoving => {
                Meet::Between { copy_locked: false }
            }
            Step::Move | Step::FenceSlots | Step::FencePrune | Step::FenceBeforeClear { .. } | Step::Clear(_) => {
                Meet::Between { copy_locked: true }
            }
            Step::StatAfter { name, .. } => Meet::Read(name),
            Step::CheckRoot => Meet::FindRoot,
            Step::CheckMove { .. } => Meet::Moved,
            Step::Unlink { name, .. } | Step::SetAside { name, .. } => Meet::Unlink(name),
            Step::RemoveRoot { .. } => Meet::RmdirRoot,
            _ => Meet::Inside,
        }
    }

    pub fn start(shared: bool) -> Self {
        Self {
            step: Step::FreeList,
            at: None,
            mode: Capture::Whole,
            since: 0,
            capture: CaptureSet::new(),
            kept: BTreeSet::new(),
            met: BTreeSet::new(),
            stack: vec![],
            left: None,
            left_by: BTreeSet::new(),
            freeing: vec![],
            unproven: shared,
        }
    }
}

fn stat(s: &State, obj: Obj) -> Stat<Obj> {
    let ctime = match s.fs.kind(obj) {
        Kind::File { ctime, .. } => i128::from(ctime),
        Kind::Dir { .. } => 0,
    };
    Stat { identity: obj, size: 2, mtime: ctime, ctime }
}

fn bytes(s: &State, obj: Obj) -> Option<Bytes> {
    match s.fs.kind(obj) {
        Kind::File { bytes, .. } => Some(bytes),
        Kind::Dir { .. } => None,
    }
}

fn is_mount(s: &State, obj: Obj) -> bool {
    matches!(s.fs.kind(obj), Kind::Dir { mount: true })
}

/// Reasons that hold until a person acts: the next run leaves the entry again.
fn lasting(left: Left) -> bool {
    matches!(left, Left::Unreadable | Left::OtherMount | Left::NotEmpty)
}

impl PruneModel {
    pub(super) fn step(&self, s: &mut State) {
        let mut run = s.run.take().expect("running");
        match self.at(s, &mut run) {
            Some(step) => {
                run.step = step;
                s.run = Some(run);
            }
            None if self.replay.is_some() => s.last_left = run.left_by,
            None => {}
        }
    }

    /// Runs the current step; `None` once the run ended.
    fn at(&self, s: &mut State, run: &mut Run) -> Option<Step> {
        let weak = self.weakening;
        match run.step {
            Step::FreeList => {
                run.freeing = s.fs.list(FREEING);
                Some(Step::FreeNext)
            }
            Step::FreeNext => match run.freeing.pop() {
                Some(name) => Some(Step::Lease { name }),
                None => Some(Step::RewriteRecord),
            },
            // The record keeps only the entries still there, once their unlinks are on disk: an unlink a power cut
            // undid would bring back an entry no record names.
            Step::RewriteRecord => {
                if weak != Weakening::RecordBeforeFreeingSync {
                    s.fs.fsync(FREEING);
                }
                let listed = s.fs.list(FREEING);
                s.records.retain(|name, _| listed.contains(name));
                // A run with no generation left only frees.
                if s.record.is_none() { None } else { Some(Step::Locate) }
            }
            Step::Lease { name } => {
                let Some(obj) = s.fs.at(FREEING, name) else { return Some(Step::FreeNext) };
                if run.unproven && weak != Weakening::FreeOnSharedVolume {
                    s.seen.insert(Seen::AsideUnproven);
                    return Some(Step::FreeNext);
                }
                // The kernel refuses the lease while a process holds the file open or mapped.
                let unused = weak == Weakening::FreeWithoutLease || !(s.hidden && obj == A);
                Some(Step::ReadAside { name, obj, unused })
            }
            Step::ReadAside { name, obj, unused } => Some(self.read_aside(s, name, obj, unused)),
            Step::FreeAside { name, obj } => {
                if s.fs.at(FREEING, name) == Some(obj) {
                    s.fs.unlink(FREEING, name);
                    s.seen.insert(Seen::AsideFreed);
                    // Freeing compares content, so a file swapped in with bytes some saved file held loses nothing.
                    // A file a power cut left under its old name too loses nothing: that name keeps it for the walk.
                    let held_to_write = (s.hidden || s.remote) && obj == A;
                    let unsaved = bytes(s, obj).is_some_and(|b| !s.stored.iter().any(|(_, saved)| *saved == b));
                    s.lost |= !s.fs.is_named(obj) && (held_to_write || unsaved);
                }
                Some(Step::FreeNext)
            }
            Step::Locate => self.locate(s, run),
            Step::Move => {
                let name = FRESH + s.runs;
                let moved = s.fs.at(SLOTS, SLOT);
                if !s.fs.rename_exclusive((SLOTS, SLOT), (PRUNE, name)) {
                    return end(s, Outcome::Kept(Kept::Moved));
                }
                if moved != Some(ROOT) {
                    s.misplaced = moved;
                }
                Some(Step::CheckMove { name })
            }
            Step::CheckMove { name } => {
                if s.fs.at(PRUNE, name) != Some(ROOT) && weak != Weakening::NoMoveCheck {
                    return Some(Step::MoveBack { name });
                }
                run.at = Some(name);
                Some(if weak == Weakening::NoMoveFence { Step::List { delete: false } } else { Step::FenceSlots })
            }
            Step::MoveBack { name } => {
                if weak != Weakening::NoMoveBack && s.fs.rename_exclusive((PRUNE, name), (SLOTS, SLOT)) {
                    s.seen.insert(Seen::MovedBack);
                } else if s.fs.at(SLOTS, SLOT).is_some() {
                    s.seen.insert(Seen::StrandedReported);
                }
                // Left out only when the slot refused it; a free slot it was not moved back into stays misplaced.
                if s.fs.at(SLOTS, SLOT).is_some() {
                    strand(s, false);
                }
                end(s, Outcome::Kept(Kept::IdentityMismatch))
            }
            Step::FenceSlots => {
                s.fs.fsync(SLOTS);
                Some(Step::FencePrune)
            }
            Step::FencePrune => {
                s.fs.fsync(PRUNE);
                Some(Step::List { delete: false })
            }
            Step::List { delete } => {
                // A write through a mapping or a descriptor that moves no stamp shows only as a holder, so one that came
                // since the run looked keeps the generation before anything is removed.
                if delete && s.held {
                    s.seen.insert(Seen::HeldKept);
                    return end(s, Outcome::Kept(Kept::Held));
                }
                // The holder scan names processes by path, so the root is looked for at its name after it.
                if delete && run.at.and_then(|name| s.fs.at(PRUNE, name)) != Some(ROOT) {
                    return moved_out(s);
                }
                run.stack = vec![Frame { dir: ROOT, names: s.fs.list(ROOT), parent: None }];
                Some(if delete { Step::RecordAside } else { Step::CaptureNext })
            }
            Step::CaptureNext => Some(self.capture_next(s, run)),
            Step::CaptureOpenDir { dir, name, seen } => {
                if s.fs.at(dir, name) == Some(seen) {
                    run.capture.insert(seen, Saved { captured: Captured::Saved { ctime: 0 }, bytes: None, name });
                    run.stack.push(Frame { dir: seen, names: s.fs.list(seen), parent: Some((dir, name)) });
                }
                Some(Step::CaptureNext)
            }
            Step::OpenFile { dir, name, before } => {
                let Some(fd) = s.fs.at(dir, name) else { return Some(Step::CaptureNext) };
                let readable = matches!(s.fs.kind(fd), Kind::File { readable: true, .. });
                if !readable {
                    let key = if weak == Weakening::IdentityFromStat { before.identity } else { fd };
                    left_out(s, run, key, name, Left::Unreadable);
                    return Some(Step::CaptureNext);
                }
                let (opened, started) = (stat(s, fd), s.clock);
                Some(Step::ReadFirst { name, before, fd, opened, started })
            }
            Step::ReadFirst { name, before, fd, opened, started } => {
                let first = bytes(s, fd).expect("a file").0;
                Some(Step::ReadSecond { name, before, fd, opened, started, first })
            }
            Step::ReadSecond { name, before, fd, opened, started, first } => {
                let bytes = (first, bytes(s, fd).expect("a file").1);
                Some(Step::StatAfter { name, before, fd, opened, started, bytes })
            }
            Step::StatAfter { name, before, fd, opened, started, bytes } => {
                let after = stat(s, fd);
                let (key, captured) = self.admit(before, opened, after, started);
                if let Captured::Left(why) = captured {
                    s.seen.insert(Seen::Left(why.into()));
                }
                run.capture.insert(key, Saved { captured, bytes: Some(bytes), name });
                Some(Step::CaptureNext)
            }
            Step::CommitRemoving => {
                if s.last_capture != run.since && weak != Weakening::NoCommitCheck {
                    s.seen.insert(Seen::CapturedMeanwhile);
                    return end(s, Outcome::Kept(Kept::CapturedMeanwhile));
                }
                commit_capture(s, run, weak);
                Some(Step::List { delete: true })
            }
            Step::RecordAside => {
                if weak != Weakening::SetAsideBeforeRecordFlushed {
                    record_aside(s, run);
                }
                Some(Step::DeleteNext)
            }
            Step::DeleteNext => self.delete_next(s, run),
            Step::SetAside { dir, name, seen, ctime } => {
                set_aside(s, run, dir, name, seen, ctime);
                Some(Step::DeleteNext)
            }
            Step::DeleteOpenDir { dir, name, seen } => {
                match s.fs.at(dir, name) {
                    Some(now) if now != seen => leave(s, run, name, Left::SwappedBeforeOpen),
                    Some(now) if is_mount(s, now) && weak != Weakening::NoContainment => {
                        leave(s, run, name, Left::OtherMount)
                    }
                    Some(now) => run.stack.push(Frame { dir: now, names: s.fs.list(now), parent: Some((dir, name)) }),
                    None => {}
                }
                Some(Step::DeleteNext)
            }
            Step::Unlink { dir, name, seen, ctime } => {
                unlink(s, run, dir, name, seen, ctime);
                Some(Step::DeleteNext)
            }
            Step::Rmdir { dir, name } => {
                match s.fs.at(dir, name) {
                    Some(now) if !matches!(s.fs.kind(now), Kind::Dir { .. }) => {
                        leave(s, run, name, Left::Denied { errno: 20 })
                    }
                    Some(now) if !s.fs.is_empty_dir(now) => leave(s, run, name, Left::NotEmpty),
                    Some(now) => {
                        s.uncontained |= is_mount(s, dir) || is_mount(s, now);
                        s.fs.unlink(dir, name);
                    }
                    None => {}
                }
                Some(Step::DeleteNext)
            }
            Step::CommitRootRemoving => {
                s.record = Some(Recorded::RootRemoving);
                Some(Step::CheckRoot)
            }
            Step::CheckRoot => match run.at {
                Some(name) if s.fs.at(PRUNE, name) == Some(ROOT) => Some(Step::RemoveRoot { name }),
                _ => moved_out(s),
            },
            Step::RemoveRoot { name } => {
                match s.fs.at(PRUNE, name) {
                    Some(now) if s.fs.is_empty_dir(now) => {
                        if now != ROOT {
                            s.seen.insert(Seen::ResidueRootSwap);
                        }
                        s.fs.unlink(PRUNE, name);
                    }
                    Some(_) => {
                        s.seen.insert(Seen::Left(Left::NotEmpty.into()));
                        run.left_by.insert((None, Left::NotEmpty.into()));
                        return end(s, Outcome::Partial { lasting: false });
                    }
                    None => return moved_out(s),
                }
                let outcome = Outcome::Freed;
                Some(if weak == Weakening::NoRootFence {
                    Step::Clear(outcome)
                } else {
                    Step::FenceBeforeClear { slots: false, outcome }
                })
            }
            Step::FenceBeforeClear { slots: true, outcome } => {
                s.fs.fsync(SLOTS);
                Some(Step::FenceBeforeClear { slots: false, outcome })
            }
            Step::FenceBeforeClear { slots: false, outcome } => {
                s.fs.fsync(PRUNE);
                Some(Step::Clear(outcome))
            }
            Step::Clear(outcome) => {
                s.record = None;
                end(s, outcome)
            }
        }
    }

    /// Looks for the generation by identity, in its slot and then in the prune area, and takes the resume row.
    fn locate(&self, s: &mut State, run: &mut Run) -> Option<Step> {
        let recorded = s.record.expect("a run starts only with a record");
        if run.unproven && self.weakening != Weakening::FreeOnSharedVolume {
            s.seen.insert(Seen::UnprovenKept);
            return end(s, Outcome::Kept(Kept::Unproven));
        }
        if recorded != Recorded::Retired {
            s.seen.insert(Seen::Resumed);
        }
        let in_prune = s.fs.name_of(PRUNE, ROOT);
        if recorded == Recorded::Retired && in_prune.is_some() {
            s.seen.insert(Seen::FoundMoved);
        }
        let listed: Vec<Obj> =
            s.fs.list(PRUNE)
                .into_iter()
                .filter(|name| Some(*name) != in_prune)
                .filter_map(|name| s.fs.at(PRUNE, name))
                .collect();
        if !listed.is_empty() {
            s.seen.insert(Seen::StrandedReported);
        }
        if self.weakening == Weakening::ClearsPruneArea {
            for name in s.fs.list(PRUNE).into_iter().filter(|name| Some(*name) != in_prune) {
                s.fs.unlink(PRUNE, name);
            }
        }
        if s.stranded.iter().any(|(obj, by_kill)| *by_kill && listed.contains(obj)) {
            s.seen.insert(Seen::StrandedByKillListed);
        }
        let location = if s.fs.at(SLOTS, SLOT) == Some(ROOT) {
            Location::Slot
        } else if in_prune.is_some() {
            Location::Prune { empty: s.fs.is_empty_dir(ROOT) }
        } else {
            Location::Nowhere
        };
        run.at = in_prune;
        run.since = s.last_capture;
        let mut row = prune::next(recorded, location);
        if self.weakening == Weakening::WholeAfterRemovalBegan {
            row = match row {
                Next::Move(_) => Next::Move(Capture::Whole),
                Next::Capture(_) => Next::Capture(Capture::Whole),
                other => other,
            };
        }
        if matches!(row, Next::Move(_) | Next::Capture(_)) && s.held {
            s.seen.insert(Seen::HeldKept);
            return end(s, Outcome::Kept(Kept::Held));
        }
        match row {
            Next::Move(mode) => {
                run.mode = mode;
                Some(Step::Move)
            }
            // A run cut between its move and the fence left the move in memory only: fence again before anything is
            // recorded after it.
            Next::Capture(mode) => {
                run.mode = mode;
                Some(if self.weakening == Weakening::NoMoveFence {
                    Step::List { delete: false }
                } else {
                    Step::FenceSlots
                })
            }
            Next::RemoveRoot => Some(Step::CheckRoot),
            Next::Missing => {
                s.seen.insert(Seen::Missing);
                Some(Step::FenceBeforeClear { slots: true, outcome: Outcome::Missing })
            }
        }
    }

    fn capture_next(&self, s: &mut State, run: &mut Run) -> Step {
        let Some(frame) = run.stack.last_mut() else { return Step::CommitRemoving };
        let Some(name) = frame.names.pop() else {
            run.stack.pop();
            return Step::CaptureNext;
        };
        let dir = frame.dir;
        let Some(obj) = s.fs.at(dir, name) else { return Step::CaptureNext };
        match s.fs.kind(obj) {
            Kind::Dir { mount: true } if self.weakening != Weakening::NoContainment => Step::CaptureNext,
            Kind::Dir { .. } => {
                run.met.insert(name);
                Step::CaptureOpenDir { dir, name, seen: obj }
            }
            Kind::File { ctime, .. } if class(name) == Class::Cache => {
                run.met.insert(name);
                let captured = Captured::Saved { ctime: i128::from(ctime) };
                run.capture.insert(obj, Saved { captured, bytes: None, name });
                Step::CaptureNext
            }
            Kind::File { .. } => {
                run.met.insert(name);
                Step::OpenFile { dir, name, before: stat(s, obj) }
            }
        }
    }

    /// Judges a read with the engine's rule, or with a guard removed.
    fn admit(&self, before: Stat<Obj>, opened: Stat<Obj>, after: Stat<Obj>, started: u8) -> (Obj, Captured) {
        let started = i128::from(started);
        let read = |granule| Read { before, opened, after, started, granule };
        match self.weakening {
            Weakening::IdentityFromStat => {
                let identity = before.identity;
                let same = |stat: Stat<Obj>| Stat { identity, ..stat };
                let read = Read { opened: same(opened), after: same(after), ..read(1) };
                (identity, prune::admit(&read))
            }
            Weakening::NoReadCheck => (opened.identity, Captured::Saved { ctime: after.ctime }),
            Weakening::NoRacyRule => (opened.identity, prune::admit(&read(0))),
            _ => (opened.identity, prune::admit(&read(if self.stamps_count_writes() { 0 } else { 1 }))),
        }
    }

    fn delete_next(&self, s: &mut State, run: &mut Run) -> Option<Step> {
        let Some(frame) = run.stack.last_mut() else { unreachable!("the root frame ends the walk") };
        let Some(name) = frame.names.pop() else {
            let done = run.stack.pop().expect("a frame");
            if done.parent.is_none() && self.weakening == Weakening::SetAsideBeforeRecordFlushed {
                record_aside(s, run);
            }
            return match done.parent {
                Some((dir, name)) => Some(Step::Rmdir { dir, name }),
                None if run.left.is_some() => end(s, Outcome::Partial { lasting: run.left == Some(true) }),
                None => Some(Step::CommitRootRemoving),
            };
        };
        let dir = frame.dir;
        let Some(obj) = s.fs.at(dir, name) else { return Some(Step::DeleteNext) };
        let directory = matches!(s.fs.kind(obj), Kind::Dir { .. });
        let same_mount = !is_mount(s, obj) || self.weakening == Weakening::NoContainment;
        let ctime = stat(s, obj).ctime;
        let captured = run.capture.get(&obj).map(|saved| saved.captured);
        // The bytes this run read, as a content id the commit's trees are checked for: what happened to the file
        // after the read is the ctime check's.
        let read = run.capture.get(&obj).and_then(|saved| saved.bytes);
        let held = match read {
            Some(bytes) if run.kept.contains(&(obj, bytes)) => Held::Saved,
            _ if class(name) == Class::Cache => Held::Cache,
            _ if self.weakening == Weakening::NoHeldCheck => Held::Saved,
            _ => Held::Nowhere,
        };
        let decision = match self.weakening {
            Weakening::NoCaptureSet if same_mount => Ok(()),
            Weakening::NoCtimeCheck => {
                let ctime = match captured {
                    Some(Captured::Saved { ctime }) => ctime,
                    _ => ctime,
                };
                prune::may_remove(Met { directory, same_mount, ctime }, captured, held)
            }
            _ => prune::may_remove(Met { directory, same_mount, ctime }, captured, held),
        };
        Some(match decision {
            Err(why) => {
                leave(s, run, name, why);
                Step::DeleteNext
            }
            Ok(()) if directory => Step::DeleteOpenDir { dir, name, seen: obj },
            // A saved file is set aside for a later run to free; a cache's file, or one a guard removed lets through,
            // is unlinked.
            Ok(()) if held == Held::Saved && class(name) != Class::Cache => {
                Step::SetAside { dir, name, seen: obj, ctime: u8::try_from(ctime).expect("a tick") }
            }
            Ok(()) => Step::Unlink { dir, name, seen: obj, ctime: u8::try_from(ctime).expect("a tick") },
        })
    }
}

impl PruneModel {
    /// Judges a set-aside entry with the engine's rule, or with a guard removed, and backs up bytes that moved.
    fn read_aside(&self, s: &mut State, name: Name, obj: Obj, unused: bool) -> Step {
        let content = bytes(s, obj);
        let recorded = s.records.get(&name).copied();
        let verdict = match (self.weakening, recorded) {
            (Weakening::FreeOnContentMismatch, Some(Aside::Saved(_))) if unused => Free::Free,
            (Weakening::FreeWithNoRecord, None) => Free::Free,
            _ => {
                let holding = if unused { Holding::Nobody } else { Holding::Someone };
                prune::may_free(&AsideFound { recorded, holding, content })
            }
        };
        match verdict {
            Free::Free => return Step::FreeAside { name, obj },
            Free::BackUp => {
                if let Some(b) = content {
                    s.stored.insert((obj, b));
                    s.records.insert(name, if recorded.is_some() { Aside::Saved(b) } else { Aside::BackedUp });
                    s.seen.insert(Seen::AsideBackedUp);
                }
            }
            Free::Keep(Left::InUse) => {
                s.seen.insert(Seen::AsideInUse);
            }
            Free::Keep(_) => {}
        }
        Step::FreeNext
    }
}

/// Records, durably, the bytes the capture saved of each file it read, by the name its identity takes in the freeing
/// area.
fn record_aside(s: &mut State, run: &Run) {
    for (obj, saved) in &run.capture {
        // A name already taken keeps its own record: another file may have been swapped in at an earlier rename.
        if let (Captured::Saved { .. }, Some(b)) = (saved.captured, saved.bytes)
            && class(saved.name) != Class::Cache
            && s.fs.at(FREEING, *obj).is_none()
        {
            s.records.insert(*obj, Aside::Saved(b));
        }
    }
}

/// Renames whatever holds the name now into the freeing area, under the identity the walk checked. A name already
/// taken there by that same file leaves only this name to go.
fn set_aside(s: &mut State, run: &mut Run, dir: Obj, name: Name, seen: Obj, ctime: u8) {
    let Some(now) = s.fs.at(dir, name) else { return };
    if matches!(s.fs.kind(now), Kind::Dir { .. }) {
        leave(s, run, name, Left::Denied { errno: 1 });
        return;
    }
    let Kind::File { ctime: now_ctime, .. } = s.fs.kind(now) else { unreachable!("checked") };
    if now != seen {
        s.seen.insert(Seen::ResidueSwap);
    } else if now_ctime != ctime {
        s.seen.insert(Seen::ResidueWrite);
        s.in_gap.insert(now);
    }
    s.uncontained |= is_mount(s, dir);
    // A write a stamp showed after the capture, outside this gap, should have kept the file for the next capture.
    if let Kind::File { bytes: now_bytes, .. } = s.fs.kind(now)
        && run.capture.get(&seen).and_then(|saved| saved.bytes) != Some(now_bytes)
    {
        let late = s.visible.contains(&(now, now_bytes)) && !s.stored.contains(&(now, now_bytes));
        s.detoured |= late && now == seen && !s.in_gap.contains(&now);
    }
    if s.fs.rename_exclusive((dir, name), (FREEING, seen)) {
        s.removed_by_loom.insert(name);
    } else if s.fs.at(FREEING, seen) == Some(now) {
        s.fs.unlink(dir, name);
        s.removed_by_loom.insert(name);
    } else {
        leave(s, run, name, Left::NotEmpty);
    }
}

/// Takes what the run misplaced as left in the prune area, unless it is back in its slot.
pub(super) fn strand(s: &mut State, by_kill: bool) {
    if let Some(obj) = s.misplaced.take()
        && s.fs.at(SLOTS, SLOT) != Some(obj)
    {
        s.stranded.insert(obj, by_kill);
    }
}

/// Ends the run with its report.
fn end(s: &mut State, outcome: Outcome) -> Option<Step> {
    s.last = Some(outcome);
    None
}

/// Another process moved the root out of the prune area, so nothing more is removed from it.
fn moved_out(s: &mut State) -> Option<Step> {
    s.seen.insert(Seen::MovedOutKept);
    end(s, Outcome::Kept(Kept::MovedOut))
}

fn left_out(s: &mut State, run: &mut Run, key: Obj, name: Name, why: Left) {
    s.seen.insert(Seen::Left(why.into()));
    run.capture.insert(key, Saved { captured: Captured::Left(why), bytes: None, name });
}

fn leave(s: &mut State, run: &mut Run, name: Name, why: Left) {
    s.seen.insert(Seen::Left(why.into()));
    run.left = Some(run.left.unwrap_or(true) && lasting(why));
    run.left_by.insert((Some(name), why.into()));
}

/// Saves the capture and records that removal began. Only a whole capture reads an absent file as deleted.
fn commit_capture(s: &mut State, run: &mut Run, weakening: Weakening) {
    let mut changed = false;
    if run.mode == Capture::Whole {
        let deleted: Vec<Name> = s.tree.iter().copied().filter(|p| !run.met.contains(p)).collect();
        s.false_deletion |= deleted.iter().any(|p| s.removed_by_loom.contains(p));
        for path in deleted {
            s.tree.remove(&path);
            changed |= s.change.remove(&path).is_some();
        }
    }
    let save = s.last_capture + 1;
    let misses_carried = matches!(weakening, Weakening::CarriedNotBackedUp | Weakening::NoHeldCheck);
    for (obj, saved) in &run.capture {
        if let (Captured::Saved { ctime }, Some(bytes)) = (saved.captured, saved.bytes)
            && class(saved.name) == Class::Ignored
        {
            let carried = ctime == 0;
            if !(carried && misses_carried) {
                s.backups.push(bytes);
                s.stored.insert((*obj, bytes));
                run.kept.insert((*obj, bytes));
                s.seen.insert(if carried { Seen::CarriedBackedUp } else { Seen::IgnoredBackedUp });
            }
        } else if let (Captured::Saved { .. }, Some(bytes)) = (saved.captured, saved.bytes) {
            if let Some(&(now, by)) = s.change.get(&saved.name) {
                s.undone |= by > run.since && now != bytes;
            }
            changed |= super::world::save_in_change(s, saved.name, bytes, save);
            s.stored.insert((*obj, bytes));
            run.kept.insert((*obj, bytes));
            s.tree.insert(saved.name);
            if saved.name == super::NAME_P {
                s.seen.insert(Seen::PlantSaved);
            }
        }
    }
    if changed {
        s.last_capture = save;
    }
    s.record = Some(Recorded::Removing);
}

/// `unlinkat` without `AT_REMOVEDIR`, on whatever holds the name now. Checks what it removed against what loom saved.
fn unlink(s: &mut State, run: &mut Run, dir: Obj, name: Name, seen: Obj, ctime: u8) {
    let Some(now) = s.fs.at(dir, name) else { return };
    if matches!(s.fs.kind(now), Kind::Dir { .. }) {
        leave(s, run, name, Left::Denied { errno: 1 });
        return;
    }
    s.fs.unlink(dir, name);
    s.removed_by_loom.insert(name);
    s.uncontained |= is_mount(s, dir);
    let Kind::File { bytes, ctime: now_ctime, .. } = s.fs.kind(now) else { unreachable!("checked") };
    if now != seen {
        s.seen.insert(Seen::ResidueSwap);
    } else if now_ctime != ctime {
        s.seen.insert(Seen::ResidueWrite);
    } else if class(name) == Class::Cache {
        s.seen.insert(Seen::CacheRemoved);
    } else if !s.stored.contains(&(now, bytes)) {
        s.lost = true;
    }
}
