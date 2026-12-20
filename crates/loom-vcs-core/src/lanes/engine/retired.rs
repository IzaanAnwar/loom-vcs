//! Capturing retired generations into their changes: those written since the last look, at each operation before its
//! target is chosen, and after an update for writes that landed in the publish window. A prune holds only its own lock
//! while it removes files, so these captures run beside it and read its record's state when they save.

use super::Backup;
use super::transact::{self, Stored};
use crate::Result;
use crate::lanes::backend::{Capture, CopyBackend, Epoch};
use crate::lanes::decide::prune::State as PruneState;
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, GenId};
use crate::lanes::lane::Retired;

/// What a capture of a retired generation saved: the entry as saved, what became of the capture, and its backups.
pub(super) struct Captured {
    pub after: Retired,
    pub saved: Stored,
    pub backups: Vec<Backup>,
}

/// Captures a retired generation and saves what changed since its last capture. A missing file is a deletion only
/// while no prune has begun removing files. `None` when a prune began removing, or ended, between the read and the
/// save, so the read may have seen its removals.
pub(super) fn capture(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    copy: CopyId,
    retired: &Retired,
) -> Result<Option<Captured>> {
    let mode = if retired.prune == PruneState::Retired { Capture::Whole } else { Capture::AfterRemovalBegan };
    let captured = backend.capture(history.trees_mut(), &retired.generation, &retired.last_capture, mode)?;
    let (saved, _) = transact::save_following(history, retired.change.as_ref(), |c| {
        let generation = retired.generation.id;
        let Some(now) = c.lanes.retired_generation(c.nodes, copy, generation)? else { return Ok(None) };
        if mode == Capture::Whole && now.prune != PruneState::Retired {
            return Ok(None);
        }
        let saved = c.keep(&retired.last_capture, &captured)?;
        let next = Retired { last_capture: captured.clone(), ..now };
        if saved.advances_base() && captured != retired.last_capture {
            c.lanes.put_retired(c.nodes, copy, &next)?;
        }
        Ok(Some((next, saved, c.backups.clone())))
    })?;
    Ok(saved.map(|(next, saved, backups)| Captured {
        after: if saved.advances_base() { next } else { retired.clone() },
        saved,
        backups,
    }))
}

/// Captures the retired generations among `written`, those the backend saw written since their last saved capture,
/// and records each capture the change took. A capture that could not move its base stays listed for the next
/// operation. Returns whether any capture carried something into a change, and the backups saved.
pub(super) fn capture_written(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    copy: CopyId,
    written: &[(GenId, Epoch)],
) -> Result<(bool, Vec<Backup>)> {
    let (mut carried, mut backups) = (false, vec![]);
    for (generation, epoch) in written {
        let head = history.head()?;
        let Some(retired) = head.lanes.retired_generation(history.nodes(), copy, *generation)? else { continue };
        let Some(captured) = capture(history, backend, copy, &retired)? else { continue };
        if captured.saved.advances_base() {
            backend.captured(&retired.generation, *epoch)?;
        }
        carried |= captured.saved == Stored::Carried && captured.after.last_capture != retired.last_capture;
        backups.extend(captured.backups);
    }
    Ok((carried, backups))
}
