//! Pruning a copy's retired generations, only when a person or an agent asks: each generation is moved out of its
//! slot into the prune area, saved, recorded as `Removing`, cleared of what was saved and has not changed since, and
//! its root removed. Every step resumes from what the next run finds, in the order the prune model proved
//! (`tests/lane_model/prune`).
//!
//! The copy lock is held only for the guards, the move and the commits. The prune lock is held for the whole run, so
//! lane operations on the copy go on during the long reads and removals.

use super::area::{self, Found};
use super::transact::{self, Saved};
use super::{Backup, Why, lane_at};
use crate::Result;
use crate::lanes::backend::{CopyBackend, CopyLock, Holders, Moved, RootRemoval, Size};
use crate::lanes::decide::prune::{self, Capture, Left, Next, State as PruneState};
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, GenId, TreeId};
use crate::lanes::lane::{Binding, Retired};

/// What one prune run did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruneReport {
    pub copy: CopyId,
    /// What a close's archive did; `None` for a prune.
    pub archive: Option<ArchiveOutcome>,
    /// Entries of the prune area no record names, and entries loom did not make that the sweep backed up.
    pub found: Vec<Found>,
    pub generations: Vec<GenerationReport>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveOutcome {
    Archived,
    /// The archive is recorded but could not finish; nothing is pruned until it does.
    Pending(crate::lanes::decide::Obstruction),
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
    /// It was nowhere loom keeps generations. The record is removed; if it comes back, the area sweep backs it up.
    Missing {
        state: PruneState,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept {
    /// A process was seen using it; `--held` frees it anyway.
    HeldBy,
    /// Something else was in its slot, and was put back.
    IdentityMismatch {
        found: Binding,
        at: Option<String>,
    },
    /// It left its slot between the look and the move: the next run looks for it again.
    Moved,
    RenameUnsupported,
    RenameDenied {
        errno: i32,
    },
    /// The change is divergent: its capture is in a backup, and the generation stays until a person picks a commit.
    ChangeDivergent,
}

/// What a prune may override.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneOptions {
    /// Frees generations a process was seen using.
    pub held: bool,
}

/// Prunes every retired generation of `copy`.
pub fn prune(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    copy: CopyId,
    options: PruneOptions,
) -> Result<PruneReport> {
    // A copy's place never changes, so it is the one thing read before the locks.
    let place = lane_at(history, copy)?.place;
    let _prune_lock = backend.lock_prune(&place)?;
    let (found, retired) = {
        let _lock = backend.lock_copy(&place)?;
        let found = area::sweep(history, backend, copy)?;
        (found, history.head()?.lanes.retired(history.nodes(), copy)?)
    };
    let mut report = PruneReport { copy, archive: None, found, generations: vec![] };
    for retired in retired {
        let run = Run { history: &mut *history, backend: &mut *backend, copy, place: &place, options };
        report.generations.push(run.generation(retired)?);
    }
    Ok(report)
}

struct Run<'a> {
    history: &'a mut dyn History,
    backend: &'a mut dyn CopyBackend,
    copy: CopyId,
    place: &'a Binding,
    options: PruneOptions,
}

impl Run<'_> {
    fn generation(mut self, retired: Retired) -> Result<GenerationReport> {
        let mut report = GenerationReport {
            generation: retired.generation.id,
            location: String::new(),
            disposition: Disposition::Freed,
            size_before: None,
            left: None,
            holders: Holders::default(),
            backups: vec![],
        };
        let lock = self.backend.lock_copy(self.place)?;
        let Some(retired) = self.current(&retired)? else { return Ok(report) };
        let retired_generation = retired.generation.clone();
        let (location, at) = self.backend.locate(self.place, &retired)?;
        report.location = at;
        let next = prune::next(retired.prune, location);
        if matches!(next, Next::Move(_) | Next::Capture(_)) {
            report.holders = self.backend.holders(&retired.generation)?;
            if !report.holders.seen.is_empty() && !self.options.held {
                report.disposition = Disposition::Kept(Kept::HeldBy);
                return Ok(report);
            }
            report.size_before = Some(self.backend.size(&retired.generation)?);
        }
        report.disposition = match next {
            Next::Move(mode) => match self.backend.move_to_prune(self.place, &retired)? {
                Moved::Moved => {
                    report.location = self.backend.locate(self.place, &retired)?.1;
                    self.remove(retired, mode, lock, &mut report)?
                }
                Moved::Mismatch { found, at } => Disposition::Kept(Kept::IdentityMismatch { found, at }),
                Moved::Gone => Disposition::Kept(Kept::Moved),
                Moved::Unsupported => Disposition::Kept(Kept::RenameUnsupported),
                Moved::Denied { errno } => Disposition::Kept(Kept::RenameDenied { errno }),
            },
            Next::Capture(mode) => self.remove(retired, mode, lock, &mut report)?,
            Next::RemoveRoot => self.remove_root(&retired, lock)?,
            Next::Clear => {
                self.backend.fence(self.place)?;
                self.clear(&retired)?;
                Disposition::Freed
            }
            Next::Missing => {
                self.backend.fence(self.place)?;
                self.clear(&retired)?;
                Disposition::Missing { state: retired.prune }
            }
        };
        if let Disposition::Partial { .. } = report.disposition {
            report.left = Some(self.backend.size(&retired_generation)?);
        }
        Ok(report)
    }

    /// Saves the generation, records that removal began, removes what was saved, and removes the root. The copy lock
    /// is let go for the read and for the removals, and taken again for each commit.
    fn remove(
        &mut self,
        retired: Retired,
        mode: Capture,
        lock: Box<dyn CopyLock>,
        report: &mut GenerationReport,
    ) -> Result<Disposition> {
        // A run cut between its move and this fence left the move in memory only: nothing is recorded on top of it.
        self.backend.fence(self.place)?;
        drop(lock);
        let generation = &retired.generation;
        let (tree, set) =
            self.backend.capture_for_prune(self.history.trees_mut(), generation, &retired.last_capture, mode)?;
        let ignored = match mode {
            Capture::Whole => self.backend.archive_ignored(self.history.trees_mut(), generation)?,
            Capture::AfterRemovalBegan => None,
        };
        let lock = self.backend.lock_copy(self.place)?;
        let Some(saved) = self.commit_capture(&retired, &tree, ignored, report)? else {
            return Ok(Disposition::Kept(Kept::ChangeDivergent));
        };
        drop(lock);
        let left = self.backend.remove_captured(generation, &set)?;
        if !left.is_empty() {
            return Ok(Disposition::Partial { left });
        }
        let lock = self.backend.lock_copy(self.place)?;
        let Some(saved) = self.current(&saved)? else { return Ok(Disposition::Freed) };
        let root_removing = Retired { prune: PruneState::RootRemoving, ..saved };
        self.put(&root_removing)?;
        self.remove_root(&root_removing, lock)
    }

    /// Saves the capture into the change, the ignored files into a backup, and the state `Removing`, in one operation.
    /// `None` when the change is divergent: the capture is kept in a backup and nothing is removed.
    fn commit_capture(
        &mut self,
        retired: &Retired,
        tree: &TreeId,
        ignored: Option<TreeId>,
        report: &mut GenerationReport,
    ) -> Result<Option<Retired>> {
        let copy = self.copy;
        let ((removing, backups), _) = transact::save_following(self.history, retired.change.as_ref(), |c| {
            let Some(now) = c.lanes.retired_generation(c.nodes, copy, retired.generation.id)? else {
                return Ok((None, vec![]));
            };
            let saved = c.keep(&retired.last_capture, tree)?;
            c.backups.extend(ignored.clone().map(|tree| Backup { tree, why: Why::Ignored }));
            let backups = c.backups.clone();
            if saved == Saved::Frozen {
                return Ok((None, backups));
            }
            let removing = Retired { prune: PruneState::Removing, last_capture: tree.clone(), ..now };
            c.lanes.put_retired(c.nodes, copy, &removing)?;
            Ok((Some(removing), backups))
        })?;
        report.backups.extend(backups);
        Ok(removing)
    }

    fn remove_root(&mut self, retired: &Retired, lock: Box<dyn CopyLock>) -> Result<Disposition> {
        let outcome = self.backend.remove_root(self.place, &retired.generation)?;
        if outcome == RootRemoval::NotEmpty {
            return Ok(Disposition::Partial { left: vec![(String::new(), Left::NotEmpty)] });
        }
        self.clear(retired)?;
        drop(lock);
        Ok(Disposition::Freed)
    }

    /// The record as it is now, read under the copy lock; `None` once another run removed it.
    fn current(&self, retired: &Retired) -> Result<Option<Retired>> {
        let head = self.history.head()?;
        head.lanes.retired_generation(self.history.nodes(), self.copy, retired.generation.id)
    }

    fn put(&mut self, retired: &Retired) -> Result<()> {
        let copy = self.copy;
        transact::save(self.history, |c| c.lanes.put_retired(c.nodes, copy, retired))?;
        Ok(())
    }

    fn clear(&mut self, retired: &Retired) -> Result<()> {
        let (copy, generation) = (self.copy, retired.generation.id);
        transact::save(self.history, |c| c.lanes.remove_retired(c.nodes, copy, generation))?;
        Ok(())
    }
}
