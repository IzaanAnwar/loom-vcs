//! The publish steps: carry the copy's edits, build the next generation, record the publish, act, and record what the
//! observation after the act decided.

use super::{Run, Step, kind_of};
use crate::lanes::backend::Capture;
use crate::lanes::decide::Obstruction;
use crate::lanes::decide::prune::State as PruneState;
use crate::lanes::decide::publish::{BUILD_ATTEMPTS, LOST_BEFORE_LOCK};
use crate::lanes::engine::Chain;
use crate::lanes::engine::{retired, transact, wanted_tree};
use crate::lanes::history::ChangeTree;
use crate::lanes::ids::{GenId, TreeId};
use crate::lanes::lane::{Gen, Lane, LaneState, Pending, PendingKind, Retired};
use crate::{Error, Result};

impl Run<'_> {
    /// Carries the copy's edits, and what was written into its retired generations, into its change, then decides
    /// whether there is anything to publish. Nothing to publish ends this publish, not the operation: after a
    /// recovered one, the operation itself still runs. A run that builds nothing saves again when the look found files
    /// in the live generation that a process can write without moving their stamps, which the live capture beside the
    /// look could not know to read.
    pub(super) fn save(&mut self) -> Result<Option<Step>> {
        let place = self.lane()?.place;
        self.backend.look(&place)?;
        let (captured, target) = loop {
            let (captured, unseen_writes) = self.carry()?;
            let target = match self.state.kind {
                PendingKind::Archive => None,
                _ => Some(wanted_tree(self.history.change_tree(&self.history.head()?, &self.lane()?.change)?)),
            };
            let builds = matches!(&target, Some(Ok(tree)) if *tree != captured);
            if builds || !unseen_writes {
                break (captured, target);
            }
        };
        match target {
            None => {
                let (number, _) = transact::save(self.history, |c| Ok(c.lanes.allocate()))?;
                self.state.archive_slot = Some(GenId(number));
                Ok(Some(Step::WritePending))
            }
            Some(Err(obstruction)) => Ok(self.stop(obstruction)),
            Some(Ok(tree)) if tree == captured => Ok(self.done()),
            Some(Ok(tree)) => {
                self.state.target = Some(tree);
                Ok(Some(Step::Build))
            }
        }
    }

    /// Captures the live generation beside the look, then, once the look has ended, the retired ones written since
    /// their last capture, into their changes. Returns the live generation's capture, and whether the look found files
    /// in it that its capture could not know were written.
    fn carry(&mut self) -> Result<(TreeId, bool)> {
        let lane = self.lane()?;
        let live = lane.live.clone().ok_or_else(|| Error::Refused("the copy has no live generation".into()))?;
        // Listed before the live capture, so a write during it leaves a later epoch than the one acknowledged.
        let live_written = self.backend.written(&lane.place)?;
        let captured = self.backend.capture(self.history.trees_mut(), &live, &live.seen, Capture::Whole)?;
        let copy = self.state.copy;
        let (carried, _, backups) = transact::save_keeping(self.history, Some(&lane.change), |c| {
            let carried = c.keep(&live.seen, &captured)?.advances_base();
            if carried && captured != live.seen {
                let mut lane = c.lane(copy)?;
                lane.live = Some(Gen { seen: captured.clone(), ..live.clone() });
                c.put(&lane)?;
            }
            Ok(carried)
        })?;
        self.state.report.backups.extend(backups);
        // The live generation's writes are in the change now, so the backend need not list them again.
        if carried && let Some((_, epoch)) = live_written.iter().find(|(id, _)| *id == live.id) {
            self.backend.captured(&live, *epoch)?;
        }
        // Listed again once the look has ended, so what it saw steers the retired generations' captures.
        let unseen_writes = self.backend.looked(&lane.place)?;
        let written = self.backend.written(&lane.place)?;
        let (_, backups) = retired::capture_written(self.history, self.backend, copy, &written)?;
        self.state.report.backups.extend(backups);
        Ok((captured, unseen_writes))
    }

    /// Builds the target under a number never used before, in its own slot. A slot something else took costs one
    /// number; after a few, the copy is left as it was, and this operation backs up, records and reports the
    /// occupants.
    pub(super) fn build(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let target = self.state.target.clone().ok_or_else(|| Error::Refused("nothing to build".into()))?;
        for _ in 0..BUILD_ATTEMPTS {
            let (number, _) = transact::save(self.history, |c| Ok(c.lanes.allocate()))?;
            let generation = GenId(number);
            let trees = self.history.trees_mut();
            if let Some(binding) = self.backend.build(trees, &lane.place, generation, &target, lane.live.as_ref())? {
                self.state.building = Some(Gen { id: generation, binding, seen: target });
                return Ok(Some(Step::WritePending));
            }
        }
        self.sweep()?;
        Ok(self.stop(Obstruction::SlotTaken))
    }

    /// Records the publish before acting, so a run stopped after the act is recovered from the record. The record is
    /// written only while the change still resolves to the built tree; if another writer moved it, the build is
    /// removed and made again from the new tree.
    pub(super) fn write_pending(&mut self) -> Result<Option<Step>> {
        let (kind, next) = (self.state.kind, self.state.building.clone());
        let slot = match (&next, self.state.archive_slot) {
            (Some(built), _) => built.id,
            (None, Some(slot)) => slot,
            (None, None) => return Err(Error::Refused("a publish names no slot".into())),
        };
        let wanted = self.state.target.clone().map(ChangeTree::One);
        let lane = self.lane()?;
        let copy = self.state.copy;
        let (written, _) = transact::save_following(self.history, Some(&lane.change), |c| {
            if kind != PendingKind::Archive && Some(c.followed()?) != wanted.as_ref() {
                return Ok(false);
            }
            let mut lane = c.lane(copy)?;
            let prior = if kind == PendingKind::Create { None } else { lane.live.clone() };
            lane.pending = Some(Pending { kind, slot, next: next.clone(), prior });
            c.put(&lane)?;
            Ok(true)
        })?;
        if written {
            self.state.publisher = None;
            self.state.reacted.clear();
            return Ok(Some(Step::Act));
        }
        self.rebuild(&lane)
    }

    /// Records a build whose tree the change moved away from as abandoned, and starts the publish over from the
    /// change. After a few rebuilds the publisher lock is held until the record is written, so a busy change cannot
    /// starve the copy.
    fn rebuild(&mut self, lane: &Lane) -> Result<Option<Step>> {
        if let Some(built) = self.state.building.take() {
            let copy = lane.id;
            transact::save(self.history, |c| c.lanes.put_retired(c.nodes, copy, &abandoned(&built)))?;
        }
        self.state.rebuilds += 1;
        if self.state.rebuilds >= LOST_BEFORE_LOCK && self.state.publisher.is_none() {
            self.state.publisher = Some(self.history.lock_publisher()?);
        }
        Ok(Some(if self.state.kind == PendingKind::Create { Step::Ready } else { Step::Save }))
    }

    pub(super) fn act(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let pending = lane.pending.ok_or_else(|| Error::Refused("no publish is pending".into()))?;
        self.backend.act(&lane.place, &pending)?;
        Ok(Some(Step::Check))
    }

    pub(super) fn back(&mut self, step: Step) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let pending = lane.pending.ok_or_else(|| Error::Refused("no publish is pending".into()))?;
        let missing = || Error::Refused("the pending publish names no generation to move back".into());
        match step {
            Step::SwapBack => self.backend.swap_back(&lane.place, pending.next.as_ref().ok_or_else(missing)?)?,
            _ => self.backend.rename_back(&lane.place, pending.slot)?,
        }
        Ok(Some(Step::Recover))
    }

    /// Makes the observed publish the lane's state: the new generation is live and the one it replaced retires.
    pub(super) fn finish_publish(&mut self) -> Result<Option<Step>> {
        let copy = self.state.copy;
        let kind = self.save_lane(|c, mut lane| {
            let pending = lane.pending.take().ok_or_else(|| Error::Refused("no publish is pending".into()))?;
            if let Some(prior) = &pending.prior {
                c.lanes.put_retired(c.nodes, copy, &retire(prior, pending.slot, &lane))?;
            }
            match pending.kind {
                PendingKind::Create | PendingKind::Update => {
                    lane.state = LaneState::Active;
                    lane.live = pending.next;
                }
                PendingKind::Archive => {
                    lane.state = LaneState::Archived;
                    lane.live = None;
                }
            }
            c.put(&lane)?;
            Ok(pending.kind)
        })?;
        self.state.reacted.clear();
        self.state.report.published |= kind != PendingKind::Archive;
        self.finish_with_found();
        Ok(if kind == PendingKind::Update { Some(Step::WindowCapture) } else { self.done() })
    }

    /// Captures each retired generation once more, so writes that landed in the publish window reach the change. If
    /// any did, one more update publishes them, at most once per operation.
    pub(super) fn window_capture(&mut self) -> Result<Option<Step>> {
        let place = self.lane()?.place;
        let written = self.backend.written(&place)?;
        let (carried, backups) = retired::capture_written(self.history, self.backend, self.state.copy, &written)?;
        self.state.report.backups.extend(backups);
        if !carried || self.state.report.obstruction.is_some() {
            return Ok(self.done());
        }
        if self.state.report.chain == Chain::Published {
            self.state.report.chain = Chain::LimitReached;
            return Ok(self.done());
        }
        self.state.report.chain = Chain::Published;
        self.state.kind = PendingKind::Update;
        Ok(Some(Step::Ready))
    }

    /// The publish did not happen: the built generation retires, and the lane keeps its live generation.
    pub(super) fn retire_next(&mut self) -> Result<Option<Step>> {
        let copy = self.state.copy;
        self.save_lane(|c, mut lane| {
            let pending = lane.pending.take().ok_or_else(|| Error::Refused("no publish is pending".into()))?;
            if let Some(next) = &pending.next {
                c.lanes.put_retired(c.nodes, copy, &retire(next, pending.slot, &lane))?;
            }
            c.put(&lane)
        })?;
        self.state.reacted.clear();
        self.finish_with_found();
        Ok(self.done())
    }

    /// The build left loom's area before the act, so nothing was published and no record names it: if it comes back,
    /// the sweep finds it in the build log and records it as abandoned. The operation then runs from the start.
    pub(super) fn drop_next(&mut self) -> Result<Option<Step>> {
        self.save_lane(|c, mut lane| {
            lane.pending = None;
            c.put(&lane)
        })?;
        self.state.recovering = false;
        self.state.reacted.clear();
        self.state.kind = kind_of(self.state.op);
        self.state.building = None;
        Ok(Some(Step::Cleanup))
    }
}

/// A build that was never published, in its own slot. A prune saves what was written into it to a backup and frees it.
pub(in crate::lanes::engine) fn abandoned(build: &Gen) -> Retired {
    Retired {
        generation: build.clone(),
        slot: build.id,
        change: None,
        prune: PruneState::Retired,
        last_capture: build.seen.clone(),
    }
}

/// A generation leaving the name, or never reaching it, as a retired entry. `slot` is where it now is.
pub(in crate::lanes::engine) fn retire(generation: &Gen, slot: GenId, lane: &Lane) -> Retired {
    Retired {
        generation: generation.clone(),
        slot,
        change: Some(lane.change.clone()),
        prune: PruneState::Retired,
        last_capture: generation.seen.clone(),
    }
}
