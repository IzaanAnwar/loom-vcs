//! Reclaiming a copy's retired generations, in the order the reclaim model proved: rename into `reclaim/`, veto on a
//! seen holder, final capture, proof, the durable `unlinking` mark, unlink, remove the entry.

use super::lane_at;
use super::transact;
use crate::Result;
use crate::lanes::backend::CopyBackend;
use crate::lanes::decide::proof::{self, Proof};
use crate::lanes::decide::reclaim::{self, Evidence, Start};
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
    let place = lane_at(history, copy)?.place;
    let _lock = backend.lock_copy(&place)?;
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
                self.at_veto()?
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
        let kept = match self.veto()? {
            Some(kept) => Some(kept),
            None => {
                let generation = &self.retired.generation;
                self.backend.free_caches(self.history.trees(), generation, &self.retired.last_capture)?;
                self.capture()?;
                self.proof()?
            }
        };
        if let Some(kept) = kept {
            self.backend.move_back_from_reclaim(self.place, &self.retired)?;
            return Ok(kept);
        }
        self.mark_unlinking()?;
        self.unlink()
    }

    /// Marked: it may be partly unlinked, so it never goes back. What remains is captured and proved again.
    fn after_mark(&mut self) -> Result<Reclaimed> {
        self.capture()?;
        if let Some(kept) = self.proof()? {
            return Ok(kept);
        }
        self.unlink()
    }

    /// The final capture: late writes reach the change before anything is unlinked. Deletions are never inferred.
    fn capture(&mut self) -> Result<()> {
        let retired = &self.retired;
        let captured =
            self.backend.capture(self.history.trees_mut(), &retired.generation, &retired.last_capture, false)?;
        if captured == retired.last_capture {
            return Ok(());
        }
        let next = Retired { last_capture: captured.clone(), ..retired.clone() };
        let copy = self.copy;
        transact::save(self.history, |c| {
            c.carry(&retired.change, &retired.last_capture, &captured);
            c.lanes.put_retired(c.nodes, copy, &next)
        })?;
        self.retired = next;
        Ok(())
    }

    fn proof(&mut self) -> Result<Option<Reclaimed>> {
        let evidence = self.backend.prove(&self.retired.generation, &self.retired)?;
        Ok(match proof::judge(evidence) {
            Proof::Free => None,
            Proof::Held(why) | Proof::Unknown(why) => Some(Reclaimed::Kept(why.into())),
        })
    }

    fn mark_unlinking(&mut self) -> Result<()> {
        let marked = Retired { unlinking: true, ..self.retired.clone() };
        let copy = self.copy;
        transact::save(self.history, |c| c.lanes.put_retired(c.nodes, copy, &marked))?;
        self.retired = marked;
        Ok(())
    }

    fn unlink(&mut self) -> Result<Reclaimed> {
        self.backend.unlink(self.place, &self.retired.generation)?;
        self.remove_entry()?;
        Ok(Reclaimed::Freed)
    }

    fn remove_entry(&mut self) -> Result<()> {
        let (copy, generation) = (self.copy, self.retired.generation.id);
        transact::save(self.history, |c| c.lanes.remove_retired(c.nodes, copy, generation))?;
        Ok(())
    }
}
