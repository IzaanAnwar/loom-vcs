//! Reclaiming a copy's retired generations, in the order the reclaim model proved: rename into `reclaim/`, veto on a
//! seen holder, exclude writers, final capture, proof, the durable `unlinking` mark with the ignored files archived,
//! unlink while writers are still excluded, remove the entry.
//!
//! Status: planned, design under review. Freeing retired generations, and the proofs it rests on, may be replaced by
//! freeing only when the copy's owner asks. Nothing on disk runs this yet: only the in-memory reference backend does.

use super::transact::{self, Saved};
use super::{area, lane_at, retired};
use crate::Result;
use crate::lanes::backend::CopyBackend;
use crate::lanes::decide::proof::{self, Proof};
use crate::lanes::decide::reclaim::{self, Evidence, Here, Start};
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, GenId};
use crate::lanes::lane::{Binding, Retired};

/// What a reclaim did with one retired generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reclaimed {
    /// Unlinked, after a final capture, and the entry removed.
    Freed,
    /// Kept for now, and why: a holder was seen, or no proof could be made.
    Kept(String),
    /// It was in neither place and never marked: a volume that lost it. Nothing beyond the last capture remained.
    Gone,
    /// It was found in both places, which no step leaves; nothing was touched.
    Refused,
}

/// One reclaim result, and whether something loom did not make was found at the generation's paths (kept).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReclaimOutcome {
    pub generation: GenId,
    pub reclaimed: Reclaimed,
    pub foreign_found: bool,
}

/// Reclaims every retired generation of a copy that no process can reach. Once no holder is seen, declared caches
/// are freed before the final capture.
pub fn reclaim(history: &mut dyn History, backend: &mut dyn CopyBackend, copy: CopyId) -> Result<Vec<ReclaimOutcome>> {
    let lane = lane_at(history, copy)?;
    let place = lane.place.clone();
    let _lock = backend.lock_copy(&place)?;
    area::sweep(history, backend, &lane)?;
    let head = history.head()?;
    let mut outcomes = vec![];
    for retired in head.lanes.retired(history.nodes(), copy)? {
        let generation = retired.generation.id;
        let (reclaimed, foreign_found) = Attempt { history, backend, copy, place: &place, retired }.run()?;
        outcomes.push(ReclaimOutcome { generation, reclaimed, foreign_found });
    }
    Ok(outcomes)
}

struct Attempt<'a> {
    history: &'a mut dyn History,
    backend: &'a mut dyn CopyBackend,
    copy: CopyId,
    place: &'a Binding,
    retired: Retired,
}

impl Attempt<'_> {
    fn run(mut self) -> Result<(Reclaimed, bool)> {
        let (in_slot, in_reclaim) = self.backend.find_retired(self.place, &self.retired)?;
        let (start, foreign) = reclaim::start(Evidence { in_slot, in_reclaim, unlinking: self.retired.unlinking });
        let reclaimed = match start {
            Start::FromSlot => {
                if let Some(kept) = self.veto()? {
                    return Ok((kept, foreign));
                }
                self.backend.move_to_reclaim(self.place, &self.retired)?;
                match self.backend.find_retired(self.place, &self.retired)? {
                    (Here::Absent | Here::Foreign, Here::It) => self.at_veto()?,
                    _ => Reclaimed::Kept("its move into reclaim did not happen".into()),
                }
            }
            Start::AtVeto => self.at_veto()?,
            Start::RemainsAfterMark => self.after_mark()?,
            Start::RemoveEntry => {
                self.remove_entry()?;
                Reclaimed::Freed
            }
            Start::Gone => {
                self.remove_entry()?;
                Reclaimed::Gone
            }
            Start::Refuse => Reclaimed::Refused,
            Start::Blocked => Reclaimed::Kept("something loom did not make holds its reclaim path".into()),
        };
        Ok((reclaimed, foreign))
    }

    /// A seen holder keeps the generation. It is a reason to keep, never a proof of the opposite.
    fn veto(&mut self) -> Result<Option<Reclaimed>> {
        let holders = self.backend.holders(&self.retired.generation)?;
        Ok(holders.first().map(|h| Reclaimed::Kept(format!("held by {} (pid {})", h.command, h.pid))))
    }

    /// In `reclaim/`, not yet marked: a failed veto or proof renames it back to its slot.
    fn at_veto(&mut self) -> Result<Reclaimed> {
        if let Some(kept) = self.veto()? {
            self.backend.move_back_from_reclaim(self.place, &self.retired)?;
            return Ok(kept);
        }
        let generation = &self.retired.generation;
        self.backend.free_caches(self.history.trees(), generation, &self.retired.last_capture)?;
        match self.excluded_capture()? {
            Some(kept) => {
                self.backend.move_back_from_reclaim(self.place, &self.retired)?;
                Ok(kept)
            }
            None => self.unlink(),
        }
    }

    /// Marked: it may be partly unlinked, so it never goes back, and a missing file is never a deletion. What remains
    /// is captured and proved again.
    fn after_mark(&mut self) -> Result<Reclaimed> {
        match self.excluded_capture()? {
            Some(kept) => Ok(kept),
            None => self.unlink(),
        }
    }

    /// Excludes writers, takes the final capture, and proves no process can reach the generation and none wrote since
    /// the exclusion began; then marks it, with its ignored files archived in the same operation. The exclusion holds
    /// until the unlink ends, so a write after the capture keeps the generation for the next attempt.
    fn excluded_capture(&mut self) -> Result<Option<Reclaimed>> {
        self.backend.exclude_writers(&self.retired.generation)?;
        let kept = match self.capture()? {
            Some(kept) => Some(kept),
            None => self.proof()?,
        };
        if let Some(kept) = kept {
            self.backend.admit_writers(&self.retired.generation)?;
            return Ok(Some(kept));
        }
        self.mark_unlinking()?;
        Ok(None)
    }

    /// The final capture: late writes reach the change before anything is unlinked. While the change is divergent
    /// they cannot, so the generation is kept until a person resolves it.
    fn capture(&mut self) -> Result<Option<Reclaimed>> {
        let (saved, kept) = retired::capture(self.history, self.backend, self.copy, &self.retired)?;
        self.retired = saved;
        Ok((kept == Saved::Frozen).then(|| Reclaimed::Kept("kept: change divergent".into())))
    }

    fn proof(&mut self) -> Result<Option<Reclaimed>> {
        let evidence = self.backend.prove(&self.retired.generation, &self.retired)?;
        Ok(match proof::judge(evidence) {
            Proof::Free => None,
            Proof::Held(why) | Proof::Unknown(why) => Some(Reclaimed::Kept(why.into())),
        })
    }

    /// Marks the generation as being unlinked, and keeps its ignored files in a backup, in one operation.
    fn mark_unlinking(&mut self) -> Result<()> {
        let archive = self.backend.archive_ignored(self.history.trees_mut(), &self.retired.generation)?;
        let marked = Retired { unlinking: true, ..self.retired.clone() };
        let copy = self.copy;
        transact::save(self.history, |c| {
            c.backups.extend(archive.clone());
            c.lanes.put_retired(c.nodes, copy, &marked)
        })?;
        self.retired = marked;
        Ok(())
    }

    /// Unlinks the generation while writers are still excluded, then removes its entry only once it is gone from its
    /// reclaim path. A write that broke the exclusion leaves it marked, for the next attempt to capture.
    fn unlink(&mut self) -> Result<Reclaimed> {
        self.backend.unlink(self.place, &self.retired.generation)?;
        if self.backend.find_retired(self.place, &self.retired)?.1 == Here::It {
            self.backend.admit_writers(&self.retired.generation)?;
            return Ok(Reclaimed::Kept("its unlink did not finish".into()));
        }
        self.remove_entry()?;
        Ok(Reclaimed::Freed)
    }

    fn remove_entry(&mut self) -> Result<()> {
        let (copy, generation) = (self.copy, self.retired.generation.id);
        transact::save(self.history, |c| c.lanes.remove_retired(c.nodes, copy, generation))?;
        Ok(())
    }
}
