//! Pruning a copy's retired generations, only when a person or an agent asks: each generation is moved out of its
//! slot into the prune area, saved, recorded as `Removing`, cleared of what was saved and has not changed since, and
//! its root removed. Every run resumes from what it finds, by the rows of `decide::prune::next`.
//!
//! A file the walk may remove is set aside, not unlinked, and each run first frees what earlier runs set aside: the time
//! between the two lets any open whose path lookup began before the move finish, and the bytes a later run unlinks are
//! read and compared with the bytes saved while no other process holds the file.
//!
//! A prune is a run of steps, as a lane operation is: it can pause between two steps, letting go of the store while
//! keeping its locks, and a run dropped between two steps is a process stopped there. The copy lock is held only for
//! the guards, the move and the commits. The prune lock is held for the whole run, so lane operations on the copy go
//! on during the long reads and removals.
//!
//! The prune model (`tests/lane_model/prune`) is its own copy of these steps. It checks the shared decisions one
//! system call at a time, and the paths of its replay mode run again on this engine over the memory backend. Paths the
//! memory backend cannot make (power cuts, swapped identities, mounts, second names, racy timestamps) are covered only
//! by that model, until a backend for real directories brings tests of its own.

use super::area::{self, Found};
use super::transact::{self, Saved};
use super::{Backup, Why, lane_at};
use crate::lanes::backend::{
    CopyBackend, CopyLock, FreedAside, Holders, Located, Moved, PruneCapture, PruneRoot, RootRemoval, Size,
};
use crate::lanes::decide::locality::{Reach, Unproven};
use crate::lanes::decide::prune::{self, Capture, Left, Next, State as PruneState};
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, GenId};
use crate::lanes::lane::{Binding, Retired};
use crate::{Error, Result};

/// What one prune run did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruneReport {
    pub copy: CopyId,
    /// What a close's archive did; `None` for a prune.
    pub archive: Option<ArchiveOutcome>,
    /// Entries of the prune area no record names, and entries loom did not make that the sweep backed up.
    pub found: Vec<Found>,
    /// What this run did with what earlier runs set aside.
    pub set_aside: SetAsideReport,
    pub generations: Vec<GenerationReport>,
}

/// What a run did with what earlier runs set aside.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetAsideReport {
    pub freed: u64,
    /// Entries that stay, by name, with why.
    pub left: Vec<(String, Left)>,
    /// Entries something opened inside the set-aside area while they were freed, which loom's contract leaves out of
    /// scope: each is named, so a person can look.
    pub broken: Vec<String>,
    /// The size of what is still set aside, for the next run to free.
    pub waiting: u64,
    /// The backup of bytes that moved since they were set aside, or that no record names.
    pub backups: Vec<Backup>,
    /// Entries the record named that went with a lost set-aside area.
    pub lost: u64,
    /// The paths in their generations of kept entries whose stamps moved since they were set aside.
    pub written_after: Vec<String>,
    /// Why nothing in the volume proves an entry unused, which kept every one: the volume, the reason and the next
    /// step.
    pub unproven: Option<Unproven>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveOutcome {
    Archived,
    /// The archive is recorded but could not finish; nothing is pruned until it does.
    Pending(crate::lanes::decide::Obstruction),
    /// The archive stopped before it was recorded, for the reason given; nothing is pruned.
    NotArchived(crate::lanes::decide::Obstruction),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerationReport {
    pub generation: GenId,
    /// Where it was found, for a person to look: empty when it was nowhere loom keeps generations.
    pub location: String,
    pub disposition: Disposition,
    /// Measured before the move; `None` when nothing was measured. Its count of files with other names is what this
    /// prune does not release, and no report claims disk space was freed.
    pub size_before: Option<Size>,
    /// What is still there after a partial run.
    pub left: Option<Size>,
    pub holders: Holders,
    /// Backups this run saved: ignored files, and captures a change could not take.
    pub backups: Vec<Backup>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Disposition {
    Freed,
    /// Some entries were left, each with why. The next run saves what changed and removes the rest.
    Partial {
        left: Vec<(String, Left)>,
    },
    Kept(Kept),
    /// It was nowhere loom keeps generations. The record is removed; if it comes back, the area sweep backs it up. With
    /// `RootRemoving`, a run removed its root or another process moved it out.
    Missing {
        state: PruneState,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept {
    /// A process was seen using it; `--held` frees it anyway.
    HeldBy,
    /// Some processes could not be inspected, so one of them may be using it; `--held` frees it anyway.
    HoldersUnknown,
    /// Something else was in its slot, and was put back.
    IdentityMismatch {
        found: Binding,
        at: Option<String>,
    },
    /// It left its slot between the look and the move: the next run looks for it again.
    Moved,
    /// Another process moved it out of the prune area during the run, so nothing more is removed from it, and the next
    /// run looks for it again. A move during the walk itself leaves removed what the walk had removed by then, all of
    /// it saved first.
    MovedOut,
    RenameUnsupported,
    RenameDenied {
        errno: i32,
    },
    /// The prune area is not the one loom made, so nothing is moved into it.
    PruneAreaUnsafe,
    /// The change is divergent: its capture is in a backup, and the generation stays until a person picks a commit.
    ChangeDivergent,
    /// A lane operation captured it during this run's read: nothing was saved or removed, and the next run reads it
    /// again from what that operation saved.
    CapturedMeanwhile,
    /// A publish still pending names it or its slot: the operation that wrote it finishes first.
    Pending,
    /// Nothing proves a file unused in the copy's volume, which another machine or kernel may write, so nothing is
    /// moved or set aside; `--held` does not change that. The generation's size says what is kept.
    Unproven(Unproven),
}

/// What a prune may override.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneOptions {
    /// Frees generations a process was seen using, or that a process loom could not inspect may be using.
    pub held: bool,
}

/// Where a generation's prune stands: the step it runs next.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PruneStep {
    /// Under the copy lock: the record, the guards, where the generation is, and what to do with it.
    Look,
    /// The exclusive move into the prune area.
    Move,
    /// The slots and the prune area flushed, so a move is durable before anything is recorded on top of it.
    Fence,
    /// The long read, without the copy lock.
    Capture,
    /// Under the copy lock: the capture saved and the state `Removing`, only while the record is as the read found it.
    Commit,
    /// Without the copy lock: only what the capture saved, unchanged since, set aside.
    Remove,
    /// Under the copy lock: the state `RootRemoving`, then the root removed while empty.
    RemoveRoot,
    /// The record removed.
    Clear,
}

/// Prunes every retired generation of `copy`.
pub fn prune(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    copy: CopyId,
    options: PruneOptions,
) -> Result<PruneReport> {
    Pruning::start(history, backend, copy, options)?.finish()
}

/// A prune run, one step at a time.
pub struct Pruning<'a> {
    history: &'a mut dyn History,
    backend: &'a mut dyn CopyBackend,
    state: PausedPrune,
}

/// A prune between two steps, holding its locks but not the store, so a caller can act on the store and then resume
/// it, as another process acts between two of loom's steps.
pub struct PausedPrune {
    copy: CopyId,
    place: Binding,
    options: PruneOptions,
    /// What freeing may rest on in the copy's volume, decided once as the run starts.
    reach: Reach,
    _prune_lock: Box<dyn CopyLock>,
    copy_lock: Option<Box<dyn CopyLock>>,
    /// Generations not started yet, the next one last.
    queue: Vec<Retired>,
    current: Option<InFlight>,
    report: PruneReport,
}

/// The generation being pruned. Its root, once located in the prune area, is held by the stage that acts on it next,
/// so it is let go of when the run is done with the generation.
struct InFlight {
    /// The record as the last step under the copy lock read or wrote it.
    retired: Retired,
    stage: Stage,
    report: GenerationReport,
}

/// The step a generation runs next, with what the steps before it learned.
enum Stage {
    Look,
    Move(Capture),
    Fence(AfterFence),
    Capture(Capture, PruneRoot),
    Commit(PruneCapture, PruneRoot),
    /// What the commit saved: the walk removes only what it holds.
    Remove(PruneCapture, PruneRoot),
    RemoveRoot(PruneRoot),
    Clear(Disposition),
}

enum AfterFence {
    Capture(Capture, PruneRoot),
    Clear(Disposition),
}

impl Stage {
    fn step(&self) -> PruneStep {
        match self {
            Stage::Look => PruneStep::Look,
            Stage::Move(_) => PruneStep::Move,
            Stage::Fence(_) => PruneStep::Fence,
            Stage::Capture(..) => PruneStep::Capture,
            Stage::Commit(..) => PruneStep::Commit,
            Stage::Remove(..) => PruneStep::Remove,
            Stage::RemoveRoot(_) => PruneStep::RemoveRoot,
            Stage::Clear(_) => PruneStep::Clear,
        }
    }
}

/// What a step did to its generation.
enum Done {
    Next(Stage),
    Finished(Disposition),
}

impl<'a> Pruning<'a> {
    /// Takes the prune lock, sweeps the copy's area under the copy lock, frees what earlier runs set aside, and queues
    /// the copy's retired generations.
    pub fn start(
        history: &'a mut dyn History,
        backend: &'a mut dyn CopyBackend,
        copy: CopyId,
        options: PruneOptions,
    ) -> Result<Self> {
        // A copy's place never changes, so it is the one thing read before the locks.
        let place = lane_at(history, copy)?.place;
        let prune_lock = backend.lock_prune(&place)?;
        let (found, mut queue) = {
            let _lock = backend.lock_copy(&place)?;
            let found = area::sweep(history, backend, copy)?;
            (found, history.head()?.lanes.retired(history.nodes(), copy)?)
        };
        let reach = backend.reach(&place)?;
        let set_aside = free_set_aside(history, backend, &place, &reach)?;
        queue.reverse();
        let state = PausedPrune {
            copy,
            place,
            options,
            reach,
            _prune_lock: prune_lock,
            copy_lock: None,
            queue,
            current: None,
            report: PruneReport { copy, archive: None, found, set_aside, generations: vec![] },
        };
        Ok(Self { history, backend, state })
    }

    /// Continues a paused prune.
    pub fn resume(history: &'a mut dyn History, backend: &'a mut dyn CopyBackend, paused: PausedPrune) -> Self {
        Self { history, backend, state: paused }
    }

    /// Lets go of the store between two steps, keeping the locks.
    pub fn pause(self) -> PausedPrune {
        self.state
    }

    /// The generation and the step the run takes next; `None` once every generation is done.
    pub fn at(&self) -> Option<(GenId, PruneStep)> {
        match &self.state.current {
            Some(flight) => Some((flight.retired.generation.id, flight.stage.step())),
            None => self.state.queue.last().map(|retired| (retired.generation.id, PruneStep::Look)),
        }
    }

    /// What the run did so far: the generations it is done with.
    pub fn report(&self) -> &PruneReport {
        &self.state.report
    }

    /// Runs the remaining steps and returns what the run did.
    pub fn finish(mut self) -> Result<PruneReport> {
        while self.step()? {}
        Ok(self.state.report)
    }

    /// Runs one step; `false` once every generation is done.
    pub fn step(&mut self) -> Result<bool> {
        let mut flight = match self.state.current.take() {
            Some(flight) => flight,
            None => match self.state.queue.pop() {
                Some(retired) => InFlight::new(retired),
                None => return Ok(false),
            },
        };
        let stage = std::mem::replace(&mut flight.stage, Stage::Look);
        match self.run(&mut flight, stage)? {
            Done::Next(stage) => {
                flight.stage = stage;
                self.state.current = Some(flight);
            }
            Done::Finished(disposition) => {
                self.state.copy_lock = None;
                if let Disposition::Partial { .. } = disposition {
                    flight.report.left = Some(self.backend.size(&flight.retired.generation)?);
                }
                flight.report.disposition = disposition;
                self.state.report.generations.push(flight.report);
            }
        }
        Ok(true)
    }

    fn run(&mut self, flight: &mut InFlight, stage: Stage) -> Result<Done> {
        Ok(match stage {
            Stage::Look => self.look(flight)?,
            Stage::Move(mode) => self.move_out(flight, mode)?,
            Stage::Fence(after) => {
                self.backend.fence(&self.state.place)?;
                match after {
                    AfterFence::Capture(mode, root) => {
                        self.state.copy_lock = None;
                        Done::Next(Stage::Capture(mode, root))
                    }
                    AfterFence::Clear(disposition) => Done::Next(Stage::Clear(disposition)),
                }
            }
            Stage::Capture(mode, root) => {
                let (generation, since) = (&flight.retired.generation, &flight.retired.last_capture);
                let trees = self.history.trees_mut();
                let capture = self.backend.capture_for_prune(trees, &root, generation, since, mode)?;
                Done::Next(Stage::Commit(capture, root))
            }
            Stage::Commit(capture, root) => self.commit(flight, capture, root)?,
            Stage::Remove(committed, root) => {
                // Writes through a dirty shared mapping or an `O_NOCMTIME` descriptor leave ctime as it was, so the
                // walk's ctime check cannot see them: a process that started using the generation since Look must
                // keep it.
                if let Some(held) = self.held(flight)? {
                    return Ok(held);
                }
                // The scan names processes by path, so the root is checked for at its name only once the scan is done.
                if !self.backend.root_in_place(&self.state.place, &root)? {
                    return Ok(Done::Finished(Disposition::Kept(Kept::MovedOut)));
                }
                let trees = self.history.trees();
                let left = self.backend.set_aside_captured(trees, &root, &flight.retired.generation, &committed)?;
                if left.is_empty() {
                    Done::Next(Stage::RemoveRoot(root))
                } else {
                    Done::Finished(Disposition::Partial { left })
                }
            }
            Stage::RemoveRoot(root) => self.remove_root(flight, root)?,
            Stage::Clear(disposition) => {
                if let Disposition::Missing { .. } = disposition {
                    self.backend.forget_build(&self.state.place, &flight.retired.generation)?;
                }
                let (copy, generation) = (self.state.copy, flight.retired.generation.id);
                transact::save(self.history, |c| c.lanes.remove_retired(c.nodes, copy, generation))?;
                Done::Finished(disposition)
            }
        })
    }

    fn look(&mut self, flight: &mut InFlight) -> Result<Done> {
        self.state.copy_lock = Some(self.backend.lock_copy(&self.state.place)?);
        flight.retired = self.current(&flight.retired)?;
        if let Some(kept) = self.not_ours(&flight.retired)? {
            return Ok(Done::Finished(Disposition::Kept(kept)));
        }
        let Located { location, at, root } = self.backend.locate(&self.state.place, &flight.retired)?;
        flight.report.location = at;
        let next = prune::next(flight.retired.prune, location);
        if let Next::Move(_) | Next::Capture(_) = next {
            if let Some(held) = self.held(flight)? {
                return Ok(held);
            }
            flight.report.size_before = Some(self.backend.size(&flight.retired.generation)?);
        }
        let moved_out = Done::Finished(Disposition::Kept(Kept::MovedOut));
        // A run cut between its move and its fence left the move in memory only: nothing is recorded on top of it
        // until the fence.
        Ok(match next {
            Next::Move(mode) => Done::Next(Stage::Move(mode)),
            Next::Capture(mode) => match root {
                Some(root) if self.backend.root_in_place(&self.state.place, &root)? => {
                    Done::Next(Stage::Fence(AfterFence::Capture(mode, root)))
                }
                _ => moved_out,
            },
            Next::RemoveRoot => match root {
                Some(root) => Done::Next(Stage::RemoveRoot(root)),
                None => moved_out,
            },
            Next::Missing => {
                Done::Next(Stage::Fence(AfterFence::Clear(Disposition::Missing { state: flight.retired.prune })))
            }
        })
    }

    /// Ends the generation's run before anything moves when nothing in the copy's volume proves a file unused. Then
    /// looks for processes using the generation; ends its run when one is seen, or when some process could not be
    /// inspected, unless the run may free it anyway. A view that missed some processes is never taken as "nobody
    /// holds it".
    fn held(&mut self, flight: &mut InFlight) -> Result<Option<Done>> {
        if let Reach::Unproven(unproven) = &self.state.reach {
            let unproven = unproven.clone();
            flight.report.size_before = Some(self.backend.size(&flight.retired.generation)?);
            return Ok(Some(Done::Finished(Disposition::Kept(Kept::Unproven(unproven)))));
        }
        flight.report.holders = self.backend.holders(&flight.retired.generation, &self.state.reach)?;
        let holders = &flight.report.holders;
        let kept = match (holders.seen.is_empty(), holders.complete) {
            _ if self.state.options.held => None,
            (false, _) => Some(Kept::HeldBy),
            (true, false) => Some(Kept::HoldersUnknown),
            (true, true) => None,
        };
        Ok(kept.map(|kept| Done::Finished(Disposition::Kept(kept))))
    }

    /// Why the record is not this run's to act on: a pending publish names it or its slot, so the operation that wrote
    /// it has not finished. The slot itself is this generation's by the store, whose index moves with each record.
    fn not_ours(&self, retired: &Retired) -> Result<Option<Kept>> {
        let named = lane_at(self.history, self.state.copy)?.pending.is_some_and(|pending| {
            pending.slot == retired.slot
                || [&pending.next, &pending.prior].into_iter().flatten().any(|g| g.id == retired.generation.id)
        });
        Ok(named.then_some(Kept::Pending))
    }

    fn move_out(&mut self, flight: &mut InFlight, mode: Capture) -> Result<Done> {
        let place = &self.state.place;
        Ok(match self.backend.move_to_prune(place, &flight.retired)? {
            Moved::Moved { root, at } => {
                flight.report.location = at;
                Done::Next(Stage::Fence(AfterFence::Capture(mode, root)))
            }
            Moved::Mismatch { found, at } => Done::Finished(Disposition::Kept(Kept::IdentityMismatch { found, at })),
            Moved::Gone => Done::Finished(Disposition::Kept(Kept::Moved)),
            Moved::Unsupported => Done::Finished(Disposition::Kept(Kept::RenameUnsupported)),
            Moved::Denied { errno } => Done::Finished(Disposition::Kept(Kept::RenameDenied { errno })),
            Moved::PruneAreaUnsafe => Done::Finished(Disposition::Kept(Kept::PruneAreaUnsafe)),
        })
    }

    /// Saves the capture into the change, the ignored files into a backup, and the state `Removing`, in one operation,
    /// only while the record holds the state and the last capture the read started from: a lane operation that
    /// captured the generation meanwhile saved a newer tree, and carrying this read onto it would undo that save.
    fn commit(&mut self, flight: &mut InFlight, capture: PruneCapture, root: PruneRoot) -> Result<Done> {
        self.state.copy_lock = Some(self.backend.lock_copy(&self.state.place)?);
        let PruneCapture { tree, ignored, .. } = &capture;
        let (copy, read_from) = (self.state.copy, &flight.retired);
        let (outcome, _, backups) = transact::save_keeping(self.history, read_from.change.as_ref(), |c| {
            let now = c
                .lanes
                .retired_generation(c.nodes, copy, read_from.generation.id)?
                .ok_or_else(|| vanished(read_from))?;
            if now.prune != read_from.prune || now.last_capture != read_from.last_capture {
                return Ok(Committed::CapturedMeanwhile);
            }
            let saved = c.keep(&read_from.last_capture, tree)?;
            c.backups.extend(ignored.clone().map(|tree| Backup { tree, why: Why::Ignored }));
            if saved == Saved::Frozen {
                return Ok(Committed::Divergent);
            }
            let removing = Retired { prune: PruneState::Removing, last_capture: tree.clone(), ..now };
            c.lanes.put_retired(c.nodes, copy, &removing)?;
            Ok(Committed::Removing(removing))
        })?;
        flight.report.backups.extend(backups);
        Ok(match outcome {
            Committed::Removing(removing) => {
                flight.retired = removing;
                self.state.copy_lock = None;
                Done::Next(Stage::Remove(capture, root))
            }
            Committed::Divergent => Done::Finished(Disposition::Kept(Kept::ChangeDivergent)),
            Committed::CapturedMeanwhile => Done::Finished(Disposition::Kept(Kept::CapturedMeanwhile)),
        })
    }

    fn remove_root(&mut self, flight: &mut InFlight, root: PruneRoot) -> Result<Done> {
        if self.state.copy_lock.is_none() {
            self.state.copy_lock = Some(self.backend.lock_copy(&self.state.place)?);
        }
        let now = self.current(&flight.retired)?;
        if now.prune != PruneState::RootRemoving {
            let root_removing = Retired { prune: PruneState::RootRemoving, ..now };
            let copy = self.state.copy;
            transact::save(self.history, |c| c.lanes.put_retired(c.nodes, copy, &root_removing))?;
            flight.retired = root_removing;
        }
        Ok(match self.backend.remove_root(&self.state.place, root, &flight.retired.generation)? {
            RootRemoval::Removed => Done::Next(Stage::Clear(Disposition::Freed)),
            RootRemoval::NotEmpty => {
                Done::Finished(Disposition::Partial { left: vec![(String::new(), Left::NotEmpty)] })
            }
            RootRemoval::MovedOut => Done::Finished(Disposition::Kept(Kept::MovedOut)),
        })
    }

    /// The record as it is now, read under the copy lock.
    fn current(&self, retired: &Retired) -> Result<Retired> {
        let head = self.history.head()?;
        head.lanes
            .retired_generation(self.history.nodes(), self.state.copy, retired.generation.id)?
            .ok_or_else(|| vanished(retired))
    }
}

/// Frees what earlier runs set aside, without the copy lock, since it reads every set-aside file. What came back to be
/// backed up is committed under the copy lock before the backend records it saved, so no entry is freed on a backup
/// that a crash lost.
fn free_set_aside(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    place: &Binding,
    reach: &Reach,
) -> Result<SetAsideReport> {
    let FreedAside { freed, left, backup, saved, broken, waiting, lost, written_after } =
        backend.free_set_aside(history.trees_mut(), place, reach)?;
    let unproven = match reach {
        Reach::Unproven(unproven) if !left.is_empty() => Some(unproven.clone()),
        _ => None,
    };
    let mut backups = vec![];
    if let Some(tree) = backup {
        let backup = Backup { tree, why: Why::SetAside };
        {
            let _lock = backend.lock_copy(place)?;
            transact::save(history, |c| {
                c.backups.push(backup.clone());
                Ok(())
            })?;
        }
        backend.saved_aside(place, &saved)?;
        backups.push(backup);
    }
    Ok(SetAsideReport { freed, left, broken, waiting, backups, lost, written_after, unproven })
}

/// What a commit did.
enum Committed {
    Removing(Retired),
    Divergent,
    CapturedMeanwhile,
}

impl InFlight {
    fn new(retired: Retired) -> Self {
        let report = GenerationReport {
            generation: retired.generation.id,
            location: String::new(),
            disposition: Disposition::Freed,
            size_before: None,
            left: None,
            holders: Holders::default(),
            backups: vec![],
        };
        Self { retired, stage: Stage::Look, report }
    }
}

/// Only a prune removes a retired record, and the prune lock keeps every other prune of the copy out, so a record
/// gone under it means the store was changed by something that is not loom.
fn vanished(retired: &Retired) -> Error {
    Error::Refused(format!("the record of retired generation {} vanished under the prune lock", retired.generation.id))
}
