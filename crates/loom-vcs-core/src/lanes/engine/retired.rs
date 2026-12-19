//! Capturing retired generations into their changes: those written since the last look, at each operation before its
//! target is chosen and after an update for writes that landed in the publish window; and each once more, whole,
//! before a reclaim unlinks it.

use super::transact::{self, Saved};
use crate::Result;
use crate::lanes::backend::{Capture, CopyBackend, Epoch};
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, GenId};
use crate::lanes::lane::Retired;

/// Captures a retired generation and saves what changed since its last capture. A missing file is a deletion unless
/// loom may have removed it: anything once the generation is marked, and declared caches. Returns the entry as saved,
/// and what became of the capture.
pub(super) fn capture(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    copy: CopyId,
    retired: &Retired,
) -> Result<(Retired, Saved)> {
    let mode = if retired.unlinking { Capture::Unlinking } else { Capture::Retired };
    let captured = backend.capture(history.trees_mut(), &retired.generation, &retired.last_capture, mode)?;
    let next = Retired { last_capture: captured.clone(), ..retired.clone() };
    let (saved, _) = transact::save_following(history, Some(&retired.change), |c| {
        let saved = c.keep(&retired.last_capture, &captured)?;
        if saved.advances_base() && captured != retired.last_capture {
            c.lanes.put_retired(c.nodes, copy, &next)?;
        }
        Ok(saved)
    })?;
    Ok((if saved.advances_base() { next } else { retired.clone() }, saved))
}

/// Captures the retired generations among `written`, those the backend saw written since their last saved capture,
/// and records each capture the change took. A capture that could not move its base stays listed for the next
/// operation. Returns whether any capture carried something into a change.
pub(super) fn capture_written(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    copy: CopyId,
    written: &[(GenId, Epoch)],
) -> Result<bool> {
    let mut carried = false;
    for (generation, epoch) in written {
        let head = history.head()?;
        let Some(retired) = head.lanes.retired_generation(history.nodes(), copy, *generation)? else { continue };
        let (after, saved) = capture(history, backend, copy, &retired)?;
        if saved.advances_base() {
            backend.captured(&retired.generation, *epoch)?;
        }
        carried |= saved == Saved::Carried && after.last_capture != retired.last_capture;
    }
    Ok(carried)
}
