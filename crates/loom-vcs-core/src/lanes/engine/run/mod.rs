//! One operation on a copy as a run of steps, in the order the model checker proved. Each step is one durable save or
//! one backend act; a run stopped between any two leaves what recovery expects. This module starts a run and
//! observes; `publishing` builds, acts and records.

mod publishing;

use super::transact::{self, Change};
use super::{Op, Report, lane_at, wanted_tree};
use crate::lanes::backend::{CopyBackend, CopyLock};
use crate::lanes::decide::area::{self, Disposition, Named};
use crate::lanes::decide::recovery::{self, Recovery};
use crate::lanes::decide::{Obstruction, publish};
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, TreeId};
use crate::lanes::lane::{Gen, Lane, LaneState, Pending, PendingKind};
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
    RenameBack,
}

pub struct Run<'a> {
    history: &'a mut dyn History,
    backend: &'a mut dyn CopyBackend,
    copy: CopyId,
    op: Op,
    at: Step,
    /// The kind of the publish in progress: the op's, or a pending one's under recovery.
    kind: PendingKind,
    target: Option<TreeId>,
    building: Option<Gen>,
    finish_with: Option<Obstruction>,
    /// A publish an earlier run left pending is being recovered; the op itself runs after it.
    recovering: bool,
    report: Report,
    _lock: Box<dyn CopyLock>,
}

impl<'a> Run<'a> {
    pub(super) fn start(
        history: &'a mut dyn History,
        backend: &'a mut dyn CopyBackend,
        copy: CopyId,
        op: Op,
    ) -> Result<Self> {
        let place = lane_at(history, copy)?.place;
        let _lock = backend.lock_copy(&place)?;
        Ok(Self {
            history,
            backend,
            copy,
            op,
            at: Step::Cleanup,
            kind: kind_of(op),
            target: None,
            building: None,
            finish_with: None,
            recovering: false,
            report: Report::default(),
            _lock,
        })
    }

    /// The step the next call to `step` runs.
    pub fn at(&self) -> Step {
        self.at
    }

    /// Runs one step. Returns the report once the operation is over.
    pub fn step(&mut self) -> Result<Option<Report>> {
        let next = match self.at {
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
        };
        match next {
            Some(at) => {
                self.at = at;
                Ok(None)
            }
            None => Ok(Some(std::mem::take(&mut self.report))),
        }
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
        lane_at(self.history, self.copy)
    }

    /// Saves an edit of this copy's lane, as one operation.
    fn save_lane<T>(&mut self, mut edit: impl FnMut(&mut Change, Lane) -> Result<T>) -> Result<T> {
        let copy = self.copy;
        let (value, _) = transact::save(self.history, |c| {
            let lane = c.lane(copy)?;
            edit(c, lane)
        })?;
        Ok(value)
    }

    fn stop(&mut self, obstruction: Obstruction) -> Option<Step> {
        self.report.obstruction = Some(obstruction);
        None
    }

    /// The end of a publish. After a recovered one, the op itself starts over from the cleanup.
    fn done(&mut self) -> Option<Step> {
        if !self.recovering || self.report.obstruction.is_some() {
            return None;
        }
        self.recovering = false;
        self.kind = kind_of(self.op);
        Some(Step::Cleanup)
    }

    fn report_foreign(&mut self, binding: crate::lanes::lane::Binding) {
        if !self.report.foreign.contains(&binding) {
            self.report.foreign.push(binding);
        }
    }

    /// Removes loom's own unpublished builds; keeps, captures and records anything loom did not make.
    fn cleanup(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let copy = self.copy;
        let head = self.history.head()?;
        let retired = head.lanes.retired(self.history.nodes(), self.copy)?;
        let recorded = head.lanes.foreign(self.history.nodes(), self.copy)?;
        let pending = lane.pending.as_ref().and_then(Pending::slotted).map(|g| g.id);
        let named = Named {
            slots: retired.iter().map(|r| r.slot).chain(pending).collect(),
            retired: retired.iter().map(|r| r.generation.id).collect(),
        };
        for item in self.backend.area(&lane.place)? {
            match area::disposition(item.entry, &named) {
                Disposition::RemoveBuild => {
                    if let area::AreaEntry::Slot { generation, .. } = item.entry {
                        self.backend.remove_build(&lane.place, generation)?;
                    }
                }
                Disposition::Foreign if !recorded.contains(&item.binding) => {
                    let backup = self.backend.capture_entry(self.history.trees_mut(), &item.binding)?;
                    transact::save(self.history, |c| {
                        c.lanes.add_foreign(c.nodes, copy, &item.binding)?;
                        c.backups.push(backup.clone());
                        Ok(())
                    })?;
                    self.report_foreign(item.binding);
                }
                Disposition::Foreign => self.report_foreign(item.binding),
                Disposition::Keep => {}
            }
        }
        self.recovering = lane.pending.is_some();
        Ok(Some(if self.recovering { Step::Recover } else { Step::Ready }))
    }

    /// Matches what is at the name and the pending publish's slot, and goes where the recovery table says.
    fn observe(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let pending = lane.pending.ok_or_else(|| Error::Refused("no publish is pending".into()))?;
        let evidence = self.backend.observe(&lane.place, &pending)?;
        self.kind = pending.kind;
        self.building = pending.next.clone();
        Ok(match recovery::decide(pending.kind, evidence) {
            Recovery::Finish(obstruction) => {
                self.finish_with = obstruction;
                Some(Step::Finish)
            }
            Recovery::PublishAgain | Recovery::RenameAgain => Some(Step::Act),
            Recovery::RetireNext(obstruction) => {
                self.finish_with = Some(obstruction);
                Some(Step::RetireNext)
            }
            Recovery::SwapBackThenRetireNext(_) => Some(Step::SwapBack),
            Recovery::RenameForeignBack => Some(Step::RenameBack),
            Recovery::Refuse(obstruction) => self.stop(obstruction),
        })
    }

    fn ready(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        if self.op == Op::Create {
            return Ok(match lane.state {
                LaneState::Reserved => {
                    match wanted_tree(self.history.change_tree(&self.history.head()?, &lane.change)?) {
                        Ok(tree) => {
                            self.target = Some(tree);
                            Some(Step::Build)
                        }
                        Err(obstruction) => self.stop(obstruction),
                    }
                }
                LaneState::Active => None,
                LaneState::Archived => self.stop(Obstruction::NotActive),
            });
        }
        if self.op == Op::Archive && lane.state == LaneState::Archived {
            return Ok(None);
        }
        let at_name = self.backend.observe_name(&lane.place, lane.live.as_ref())?;
        Ok(match publish::check_ready(&lane, at_name) {
            Ok(()) => Some(Step::Save),
            Err(obstruction) => self.stop(obstruction),
        })
    }
}

fn kind_of(op: Op) -> PendingKind {
    match op {
        Op::Create => PendingKind::Create,
        Op::Update => PendingKind::Update,
        Op::Archive => PendingKind::Archive,
    }
}
