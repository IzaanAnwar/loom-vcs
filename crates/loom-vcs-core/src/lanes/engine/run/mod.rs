//! One operation on a copy as a run of steps. Each step is one durable save or one backend act, or an observation; a
//! run stopped between any two leaves what recovery expects. This module starts a run and
//! observes; `publishing` builds, acts and records.

mod publishing;

pub(super) use self::publishing::{abandoned, retire};

use std::time::Instant;

use super::area;
use super::transact::{self, Change};
use super::{Backup, Behind, Chain, Op, Report, Saved, Why, lane_at, wanted_tree};
use crate::lanes::backend::{CopyBackend, CopyLock};
use crate::lanes::decide::recovery::{self, Recovery};
use crate::lanes::decide::{Found, Obstruction, publish};
use crate::lanes::dirty::Dirty;
use crate::lanes::history::{ChangeTree, History, PublisherLock};
use crate::lanes::ids::{CopyId, GenId, TreeId};
use crate::lanes::lane::{Gen, Lane, LaneState, PendingKind};
use crate::{Error, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Cleanup,
    Recover,
    Ready,
    Save,
    Build,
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

pub struct Run<'a> {
    history: &'a mut dyn History,
    backend: &'a mut dyn CopyBackend,
    state: Paused,
}

/// A run between two steps, holding the copy's lock but not the store, so a caller can act on the store and then resume
/// it with `Lanes::resume`, as another process acts between two of loom's steps.
pub struct Paused {
    copy: CopyId,
    op: Op,
    at: Step,
    /// The kind of the publish in progress: the op's, or a pending one's under recovery. `None` while saving, which
    /// publishes no generation.
    kind: Option<PendingKind>,
    /// What the save step reads of the live generation: for a save, what its journal and its caller say was
    /// written; for every other operation the whole generation.
    reads: Dirty,
    target: Option<TreeId>,
    building: Option<Gen>,
    /// The fresh slot an archive moves the copy into.
    archive_slot: Option<GenId>,
    finish_with: Option<Obstruction>,
    /// A publish an earlier run left pending is being recovered; the op itself runs after it.
    recovering: bool,
    /// The acts done again for the pending record, each at most once.
    reacted: Vec<Step>,
    report: Report,
    /// Builds made again because the change moved before the publish was recorded.
    rebuilds: u32,
    /// Held after a few rebuilds, until the publish is recorded.
    publisher: Option<Box<dyn PublisherLock>>,
    /// Why a save ended without saving, because of a publish an earlier run left pending.
    deferred: Option<String>,
    _lock: Box<dyn CopyLock>,
}

impl Paused {
    pub fn at(&self) -> Step {
        self.at
    }

    /// The fresh slot an archive moves the copy into, once its save allocated one.
    pub fn archive_slot(&self) -> Option<GenId> {
        self.archive_slot
    }
}

impl<'a> Run<'a> {
    pub(super) fn start(
        history: &'a mut dyn History,
        backend: &'a mut dyn CopyBackend,
        copy: CopyId,
        op: Op,
        until: Option<Instant>,
    ) -> Result<Self> {
        let place = lane_at(history, copy)?.place;
        let _lock = backend.lock_copy(&place, until)?;
        let state = Paused {
            copy,
            op,
            at: Step::Cleanup,
            kind: kind_of(op),
            reads: Dirty::Unknown,
            target: None,
            building: None,
            archive_slot: None,
            finish_with: None,
            recovering: false,
            reacted: vec![],
            report: Report::default(),
            rebuilds: 0,
            publisher: None,
            deferred: None,
            _lock,
        };
        Ok(Self { history, backend, state })
    }

    /// Has the save step read only what `dirty` says was written.
    pub(super) fn read_only(&mut self, dirty: Dirty) {
        self.state.reads = dirty;
    }

    pub(super) fn resume(history: &'a mut dyn History, backend: &'a mut dyn CopyBackend, state: Paused) -> Self {
        Self { history, backend, state }
    }

    /// Lets go of the store between two steps; the copy stays locked.
    pub fn pause(self) -> Paused {
        self.state
    }

    /// The step the next call to `step` runs.
    pub fn at(&self) -> Step {
        self.state.at
    }

    /// Runs one step. Returns the report once the operation is over. A step that met a record node a sweep removed
    /// runs again on the new head: every step can run again, as it does after a crash.
    pub fn step(&mut self) -> Result<Option<Report>> {
        loop {
            let since = self.history.head()?.op;
            match self.attempt() {
                Err(Error::Stale(_)) if transact::moved_on(self.history, &since)? => {}
                done => return done,
            }
        }
    }

    fn attempt(&mut self) -> Result<Option<Report>> {
        let next = match self.state.at {
            Step::Cleanup => self.cleanup()?,
            Step::Recover | Step::Check => self.observe()?,
            Step::Ready => self.ready()?,
            Step::Save => self.save()?,
            Step::Build => self.build()?,
            Step::WritePending => self.write_pending()?,
            Step::Act => self.act()?,
            Step::Finish => self.finish_publish()?,
            Step::WindowCapture => self.window_capture()?,
            Step::SwapBack => self.back(Step::SwapBack)?,
            Step::RenameBack => self.back(Step::RenameBack)?,
            Step::RetireNext => self.retire_next()?,
            Step::DropNext => self.drop_next()?,
        };
        match next {
            Some(at) => {
                self.state.at = at;
                Ok(None)
            }
            None => self.report().map(Some),
        }
    }

    /// Runs every remaining step of a save: done, or deferred by a publish an earlier run left pending, with what
    /// recording that publish found.
    pub(super) fn finish_save(mut self) -> Result<Saved> {
        let report = loop {
            if let Some(report) = self.step()? {
                break report;
            }
        };
        Ok(match self.state.deferred.take() {
            Some(why) => Saved::Deferred { why, recovered: report.recovered },
            None => Saved::Done(report),
        })
    }

    /// Runs every remaining step.
    pub fn finish(mut self) -> Result<Report> {
        loop {
            if let Some(report) = self.step()? {
                return Ok(report);
            }
        }
    }

    fn lane(&self) -> Result<Lane> {
        lane_at(self.history, self.state.copy)
    }

    /// The report, with where the copy stands at one final look at the head.
    fn report(&mut self) -> Result<Report> {
        let mut report = std::mem::take(&mut self.state.report);
        if report.chain == Chain::Published
            && let Some(obstruction) = report.obstruction
        {
            report.chain = Chain::Stopped(obstruction);
        }
        let head = self.history.head()?;
        let lane = head
            .lanes
            .lane(self.history.nodes(), self.state.copy)?
            .ok_or_else(|| Error::NotFound(format!("copy {}", self.state.copy)))?;
        report.behind = match (&lane.state, &lane.live) {
            (LaneState::Active, Some(live)) => Some(match self.history.change_tree(&head, &lane.change)? {
                ChangeTree::One(tree) if tree == live.seen => Behind::Current,
                ChangeTree::One(tree) => Behind::Behind { tree },
                ChangeTree::Gone => Behind::ChangeGone,
                ChangeTree::Immutable(_) => Behind::ChangeImmutable,
                ChangeTree::Divergent => Behind::ChangeDivergent,
            }),
            _ => None,
        };
        Ok(report)
    }

    /// Saves an edit of this copy's lane, as one operation.
    fn save_lane<T>(&mut self, mut edit: impl FnMut(&mut Change, Lane) -> Result<T>) -> Result<T> {
        let copy = self.state.copy;
        let (value, _) = transact::save(self.history, |c| {
            let lane = c.lane(copy)?;
            edit(c, lane)
        })?;
        Ok(value)
    }

    /// Ends a save without saving, keeping its report: what its sweep and any recording found is still reported.
    fn defer(&mut self, why: &str) -> Option<Step> {
        self.state.deferred = Some(why.to_string());
        None
    }

    fn stop(&mut self, obstruction: Obstruction) -> Option<Step> {
        self.state.report.obstruction = Some(obstruction);
        None
    }

    /// The end of a publish. After a recovered one, the op itself starts over from the cleanup, with nothing of the
    /// recovered publish's build, slot or chained update; a save defers instead, so a hook never waits on more than
    /// recording what an earlier run left.
    fn done(&mut self) -> Result<Option<Step>> {
        if !self.state.recovering || self.state.report.obstruction.is_some() {
            return Ok(None);
        }
        if self.state.op == Op::Save {
            return Ok(self.defer(
                "a publish an earlier run left pending was recorded; what was written waits for the next save",
            ));
        }
        self.state.recovering = false;
        self.state.kind = kind_of(self.state.op);
        self.state.target = None;
        self.state.building = None;
        self.state.archive_slot = None;
        self.state.report.chain = Chain::None;
        Ok(Some(Step::Cleanup))
    }

    /// What a publish found as it finished. For a recovered publish it is a finding, and the operation still runs;
    /// for the operation's own publish it is the operation's outcome.
    fn finish_with_found(&mut self) {
        let found = self.state.finish_with.take();
        if self.state.recovering {
            self.state.report.recovered = found;
        } else {
            self.state.report.obstruction = found;
        }
    }

    /// Sweeps the copy's area and reports what it found that loom did not make.
    fn sweep(&mut self) -> Result<()> {
        for found in area::sweep(self.history, self.backend, self.state.copy)? {
            if let Some(tree) = &found.backup {
                self.state.report.backups.push(Backup { tree: tree.clone(), why: Why::Foreign });
            }
            if !self.state.report.found.iter().any(|f| f.binding == found.binding) {
                self.state.report.found.push(found);
            }
        }
        Ok(())
    }

    /// Records loom's own unpublished builds as abandoned; keeps, captures and records anything loom did not make.
    fn cleanup(&mut self) -> Result<Option<Step>> {
        self.sweep()?;
        self.state.recovering = self.lane()?.pending.is_some();
        Ok(Some(if self.state.recovering { Step::Recover } else { Step::Ready }))
    }

    /// Matches what is at the name and the pending publish's slot, and goes where the recovery table says. A save
    /// only records: a recovery that must act on the copy is left for the next update, and the save defers.
    fn observe(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let pending = lane.pending.ok_or_else(|| Error::Refused("no publish is pending".into()))?;
        let evidence = self.backend.observe(&lane.place, &pending)?;
        self.state.kind = Some(pending.kind);
        self.state.building = pending.next.clone();
        Ok(match recovery::decide(pending.kind, evidence) {
            Recovery::PublishAgain
            | Recovery::RenameAgain
            | Recovery::SwapBackThenRetireNext(_)
            | Recovery::RenameForeignBack
                if self.state.op == Op::Save =>
            {
                return Ok(self.defer(
                    "a publish an earlier run left pending needs an update to finish it: run update on this copy. \
                     Until then each save defers, and what was written waits in the journal",
                ));
            }
            Recovery::Finish(obstruction) => {
                self.state.finish_with = obstruction;
                Some(Step::Finish)
            }
            Recovery::PublishAgain | Recovery::RenameAgain => self.act_again(Step::Act),
            Recovery::RetireNext(obstruction) => {
                self.state.finish_with = Some(obstruction);
                Some(Step::RetireNext)
            }
            Recovery::DropNext => Some(Step::DropNext),
            Recovery::SwapBackThenRetireNext(_) => self.act_again(Step::SwapBack),
            Recovery::RenameForeignBack => self.act_again(Step::RenameBack),
            Recovery::Refuse(obstruction) => self.stop(obstruction),
        })
    }

    /// Does an act again for the pending record, once per kind of act. Another process that undoes it again could
    /// hold the run forever, so the publish is left pending, and reported, for the next operation.
    fn act_again(&mut self, step: Step) -> Option<Step> {
        if self.state.reacted.contains(&step) {
            return self.stop(Obstruction::Contended);
        }
        self.state.reacted.push(step);
        Some(step)
    }

    fn ready(&mut self) -> Result<Option<Step>> {
        // A save reads the live generation by identity, wherever it is: what is at the name does not matter.
        if self.state.kind.is_none() {
            return Ok(Some(Step::Save));
        }
        let lane = self.lane()?;
        if self.state.op == Op::Create {
            return match lane.state {
                LaneState::Reserved => self.ready_to_create(&lane),
                LaneState::Active => self.done(),
                LaneState::Archived => Ok(self.stop(Obstruction::NotActive)),
            };
        }
        match (self.state.op, lane.state) {
            (Op::Archive, LaneState::Archived) => return self.done(),
            (Op::Archive, LaneState::Reserved) => return self.close_reserved(),
            _ => {}
        }
        let at_name = self.backend.observe_name(&lane.place, lane.live.as_ref())?;
        Ok(match publish::check_ready(&lane, at_name) {
            Ok(()) => Some(Step::Save),
            Err(obstruction) => self.stop(obstruction),
        })
    }

    /// A create builds only while nothing is at the copy's name. Its rename never replaces, so a build made while the
    /// name is taken would only retire again, a whole generation on every retry. The copy's save journal is made
    /// here, under the copy lock and before the act puts the copy at its name: once a hook can write, a journal that
    /// is gone was lost, and reads as `Unknown`.
    fn ready_to_create(&mut self, lane: &Lane) -> Result<Option<Step>> {
        if self.backend.observe_name(&lane.place, None)? != Found::Absent {
            return Ok(self.stop(Obstruction::ForeignAtName));
        }
        self.backend.make_journal(&lane.place)?;
        Ok(match wanted_tree(self.history.change_tree(&self.history.head()?, &lane.change)?) {
            Ok(tree) => {
                self.state.target = Some(tree);
                Some(Step::Build)
            }
            Err(obstruction) => self.stop(obstruction),
        })
    }

    /// Archives a copy whose create never published. Recovery ran first, so nothing is pending, and no generation of
    /// loom's was ever live at the name: what the create built is retired in its slot or recorded as abandoned, for a
    /// prune. Whatever another process put at the name stays there, and the name is free for another copy.
    fn close_reserved(&mut self) -> Result<Option<Step>> {
        self.save_lane(|c, mut lane| {
            if lane.pending.is_some() {
                return Err(Error::Refused("a publish is pending".into()));
            }
            lane.state = LaneState::Archived;
            c.put(&lane)
        })?;
        self.done()
    }
}

fn kind_of(op: Op) -> Option<PendingKind> {
    match op {
        Op::Create => Some(PendingKind::Create),
        Op::Update => Some(PendingKind::Update),
        Op::Archive => Some(PendingKind::Archive),
        Op::Save => None,
    }
}
