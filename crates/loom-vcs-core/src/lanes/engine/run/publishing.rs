//! The publish steps: carry the copy's edits, build the next generation, record the publish, act, and record what the
//! observation after the act decided.

use super::{Run, Step, kind_of};
use crate::lanes::backend::{Capture, Epoch};
use crate::lanes::decide::Obstruction;
use crate::lanes::decide::prune::State as PruneState;
use crate::lanes::decide::publish::{BUILD_ATTEMPTS, LOST_BEFORE_LOCK};
use crate::lanes::engine::{Chain, Op, retired, transact, wanted_tree};
use crate::lanes::history::ChangeTree;
use crate::lanes::ids::{GenId, TreeId};
use crate::lanes::lane::{Gen, Lane, LaneState, Pending, PendingKind, Retired};
use crate::{Error, Result};

impl Run<'_> {
    /// Carries the copy's edits, and what was written into its retired generations, into its change; then, unless
    /// this run only saves, decides whether there is anything to publish. Nothing to publish ends this publish, not
    /// the operation: after a recovered one, the operation itself still runs.
    pub(super) fn save(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let saving = self.state.kind.is_none();
        let written = self.backend.written(&lane.place)?;
        let (captured, advanced) = match &lane.live {
            Some(live) => {
                let (captured, advanced) = self.carry_live(&lane, live, &written)?;
                (Some(captured), advanced)
            }
            None if saving => (None, true),
            None => return Err(Error::Refused("the copy has no live generation".into())),
        };
        let (_, backups) = retired::capture_written(self.history, self.backend, self.state.copy, &written)?;
        self.state.report.backups.extend(backups);
        self.state.report.in_history = advanced;
        if saving {
            return Ok(None);
        }
        if self.state.kind == Some(PendingKind::Archive) {
            let (number, _) = transact::save(self.history, |c| Ok(c.lanes.allocate()))?;
            self.state.archive_slot = Some(GenId(number));
            return Ok(Some(Step::WritePending));
        }
        let head = self.history.head()?;
        let target = match wanted_tree(self.history.change_tree(&head, &lane.change)?) {
            Ok(tree) => tree,
            Err(obstruction) => return Ok(self.stop(obstruction)),
        };
        if Some(&target) == captured.as_ref() {
            return self.done();
        }
        self.state.target = Some(target);
        Ok(Some(Step::Build))
    }

    /// Captures what the save reads of the live generation and carries it into the change, or into a backup when
    /// the change cannot take it. Returns the capture, and whether it became the base of the next one: not while
    /// the change is divergent. A whole capture that did is acknowledged up to the epoch `written` listed, so the
    /// backend need not list those writes again; a capture of some paths acknowledges nothing.
    fn carry_live(&mut self, lane: &Lane, live: &Gen, written: &[(GenId, Epoch)]) -> Result<(TreeId, bool)> {
        // Only a save reads less than the whole generation: what its journal and its caller name.
        let reads = if self.state.kind.is_none() { self.state.reads.paths_in(live.id) } else { None };
        let trees = self.history.trees_mut();
        let captured = match &reads {
            None => self.backend.capture(trees, live, &live.seen, Capture::Whole)?,
            Some(paths) if paths.is_empty() => live.seen.clone(),
            Some(paths) => self.backend.capture_paths(trees, live, &live.seen, paths)?,
        };
        let copy = self.state.copy;
        let (advanced, _, backups) = transact::save_keeping(self.history, Some(&lane.change), |c| {
            let advanced = c.keep(&live.seen, &captured)?.advances_base();
            if advanced && captured != live.seen {
                let mut lane = c.lane(copy)?;
                lane.live = Some(Gen { seen: captured.clone(), ..live.clone() });
                c.put(&lane)?;
            }
            Ok(advanced)
        })?;
        self.state.report.backups.extend(backups);
        if advanced
            && reads.is_none()
            && let Some((_, epoch)) = written.iter().find(|(id, _)| *id == live.id)
        {
            self.backend.captured(live, *epoch)?;
        }
        Ok((captured, advanced))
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
        let kind = self.state.kind.ok_or_else(|| Error::Bug("a save writes no pending publish".into()))?;
        let next = self.state.building.clone();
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
        Ok(Some(if self.state.kind == Some(PendingKind::Create) { Step::Ready } else { Step::Save }))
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
        if kind == PendingKind::Update {
            return Ok(Some(Step::WindowCapture));
        }
        self.done()
    }

    /// Captures each retired generation once more, so writes that landed in the publish window reach the change. If
    /// any did, one more update publishes them, at most once per operation; never in a save, which builds nothing.
    pub(super) fn window_capture(&mut self) -> Result<Option<Step>> {
        let place = self.lane()?.place;
        let written = self.backend.written(&place)?;
        let (carried, backups) = retired::capture_written(self.history, self.backend, self.state.copy, &written)?;
        self.state.report.backups.extend(backups);
        if !carried || self.state.report.obstruction.is_some() || self.state.op == Op::Save {
            return self.done();
        }
        if self.state.report.chain == Chain::Published {
            self.state.report.chain = Chain::LimitReached;
            return self.done();
        }
        self.state.report.chain = Chain::Published;
        self.state.kind = Some(PendingKind::Update);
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
        self.done()
    }

    /// The build left loom's area before the act, so nothing was published and no record names it: if it comes back,
    /// the sweep finds it in the build log and records it as abandoned. The operation then runs from the start; a
    /// save, which reaches this only recovering an earlier run's publish, defers.
    pub(super) fn drop_next(&mut self) -> Result<Option<Step>> {
        self.save_lane(|c, mut lane| {
            lane.pending = None;
            c.put(&lane)
        })?;
        self.state.building = None;
        if self.state.op == Op::Save {
            return self.done();
        }
        self.state.recovering = false;
        self.state.reacted.clear();
        self.state.kind = kind_of(self.state.op);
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
