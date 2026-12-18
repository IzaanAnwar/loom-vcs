//! The publish steps: carry the copy's edits, build the next generation, record the publish, act, and record what the
//! observation after the act decided.

use super::{Run, Step};
use crate::lanes::engine::{transact, wanted_tree};
use crate::lanes::ids::{BootId, GenId};
use crate::lanes::lane::{Gen, Lane, LaneState, Pending, PendingKind, Retired};
use crate::{Error, Result};

impl Run<'_> {
    /// Carries the copy's edits into its change, then decides whether there is anything to publish.
    pub(super) fn save(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let live = lane.live.clone().ok_or_else(|| Error::Refused("the copy has no live generation".into()))?;
        let captured = self.backend.capture(self.history.trees_mut(), &live, &live.seen, true)?;
        let copy = self.copy;
        let head = if captured == live.seen {
            self.history.head()?
        } else {
            let (_, head) = transact::save(self.history, |c| {
                let mut lane = c.lane(copy)?;
                c.carry(&lane.change, &live.seen, &captured);
                lane.live = Some(Gen { seen: captured.clone(), ..live.clone() });
                c.put(&lane)
            })?;
            head
        };
        if self.kind == PendingKind::Archive {
            return Ok(Some(Step::WritePending));
        }
        let target = match wanted_tree(self.history.change_tree(&head, &lane.change)?) {
            Ok(tree) => tree,
            Err(obstruction) => return Ok(self.stop(obstruction)),
        };
        if target == captured {
            return Ok(None);
        }
        self.target = Some(target);
        Ok(Some(Step::Build))
    }

    /// Builds the target under a number never used before, in its own slot.
    pub(super) fn build(&mut self) -> Result<Option<Step>> {
        let lane = self.lane()?;
        let target = self.target.clone().ok_or_else(|| Error::Refused("nothing to build".into()))?;
        loop {
            let (number, _) = transact::save(self.history, |c| Ok(c.lanes.allocate()))?;
            let generation = GenId(number);
            let trees = self.history.trees_mut();
            if let Some(binding) = self.backend.build(trees, &lane.place, generation, &target, lane.live.as_ref())? {
                self.building = Some(Gen { id: generation, binding, seen: target });
                return Ok(Some(Step::WritePending));
            }
        }
    }

    /// Records the publish before acting, so a run stopped after the act is recovered from the record.
    pub(super) fn write_pending(&mut self) -> Result<Option<Step>> {
        let (kind, next) = (self.kind, self.building.clone());
        self.save_lane(|c, mut lane| {
            let prior = if kind == PendingKind::Create { None } else { lane.live.clone() };
            lane.pending = Some(Pending { kind, next: next.clone(), prior });
            c.put(&lane)
        })?;
        Ok(Some(Step::Act))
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
            _ => self.backend.rename_back(&lane.place, pending.prior.as_ref().ok_or_else(missing)?)?,
        }
        Ok(Some(Step::Recover))
    }

    /// Makes the observed publish the lane's state: the new generation is live and the one it replaced retires.
    pub(super) fn finish_publish(&mut self) -> Result<Option<Step>> {
        let boot = self.backend.boot()?;
        let copy = self.copy;
        let kind = self.save_lane(|c, mut lane| {
            let pending = lane.pending.take().ok_or_else(|| Error::Refused("no publish is pending".into()))?;
            if let Some(prior) = &pending.prior {
                let slot = pending.slotted().map_or(prior.id, |g| g.id);
                c.lanes.put_retired(c.nodes, copy, &retire(prior, slot, &lane, boot))?;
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
        self.report.published |= kind != PendingKind::Archive;
        self.report.obstruction = self.finish_with.take();
        Ok(if kind == PendingKind::Update { Some(Step::WindowCapture) } else { self.done() })
    }

    /// Captures each retired generation once more, so writes that landed in the publish window reach the change. If
    /// any did, one more update publishes them, at most once per operation.
    pub(super) fn window_capture(&mut self) -> Result<Option<Step>> {
        let head = self.history.head()?;
        let mut moved = false;
        for retired in head.lanes.retired(self.history.nodes(), self.copy)? {
            let trees = self.history.trees_mut();
            let captured = self.backend.capture(trees, &retired.generation, &retired.last_capture, false)?;
            if captured != retired.last_capture {
                moved = true;
                let copy = self.copy;
                transact::save(self.history, |c| {
                    c.carry(&retired.change, &retired.last_capture, &captured);
                    let retired = Retired { last_capture: captured.clone(), ..retired.clone() };
                    c.lanes.put_retired(c.nodes, copy, &retired)
                })?;
            }
        }
        if !moved || self.report.chained || self.report.obstruction.is_some() {
            return Ok(self.done());
        }
        self.report.chained = true;
        self.kind = PendingKind::Update;
        Ok(Some(Step::Ready))
    }

    /// The publish did not happen: the built generation retires, and the lane keeps its live generation.
    pub(super) fn retire_next(&mut self) -> Result<Option<Step>> {
        let boot = self.backend.boot()?;
        let copy = self.copy;
        self.save_lane(|c, mut lane| {
            let pending = lane.pending.take().ok_or_else(|| Error::Refused("no publish is pending".into()))?;
            if let Some(next) = &pending.next {
                c.lanes.put_retired(c.nodes, copy, &retire(next, next.id, &lane, boot))?;
            }
            c.put(&lane)
        })?;
        self.report.obstruction = self.finish_with.take();
        Ok(self.done())
    }
}

/// A generation leaving the name, or never reaching it, as a retired entry. `slot` is where it now is.
fn retire(generation: &Gen, slot: GenId, lane: &Lane, boot: BootId) -> Retired {
    Retired {
        generation: generation.clone(),
        slot,
        change: lane.change.clone(),
        boot,
        unlinking: false,
        last_capture: generation.seen.clone(),
    }
}
