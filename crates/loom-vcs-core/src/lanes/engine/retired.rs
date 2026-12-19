//! Capturing retired generations into their changes: at each operation before its target is chosen, after an update
//! for writes that landed in the publish window, and once more before a reclaim unlinks one.

use super::transact::{self, Saved};
use crate::Result;
use crate::lanes::backend::{Capture, CopyBackend};
use crate::lanes::history::History;
use crate::lanes::ids::CopyId;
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

/// Captures every retired generation of a copy. Returns whether any capture carried something into a change.
pub(super) fn capture_all(history: &mut dyn History, backend: &mut dyn CopyBackend, copy: CopyId) -> Result<bool> {
    let head = history.head()?;
    let mut carried = false;
    for retired in head.lanes.retired(history.nodes(), copy)? {
        let (after, saved) = capture(history, backend, copy, &retired)?;
        carried |= saved == Saved::Carried && after.last_capture != retired.last_capture;
    }
    Ok(carried)
}
