//! Closing a copy: archive it, then prune it, bound to its `CopyId` from the start, so a name another copy takes in
//! between never redirects the prune.

use super::prune::{ArchiveOutcome, PruneOptions, PruneReport, prune};
use super::{Lanes, lane_at, transact};
use crate::lanes::backend::CopyBackend;
use crate::lanes::history::{Head, History};
use crate::lanes::ids::CopyId;
use crate::lanes::lane::{LaneState, PendingKind};
use crate::lanes::name_key::NameKey;
use crate::{Error, Result};

/// Which copy a name means to a close.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseTarget {
    Copy(CopyId),
    /// More than one copy could be meant: the copy holding the name now and archived copies that had it and still keep
    /// retired generations, or, when none does, every archived copy that had it. Nothing is done; a person picks one by
    /// its id.
    Unclear {
        copies: Vec<CopyId>,
    },
}

/// Resolves the name a person gave to close, once, and only when exactly one copy can be meant. The copy holding the
/// name is meant, unless an archived copy that had the name was not fully pruned: a close cut short and retried by name
/// after the name was reused must not prune the new copy. A name no copy holds means the archived copy that had it and
/// still keeps generations, or, when every one is pruned, the only copy that had it, which a close finishes at once.
pub fn close_target(history: &dyn History, name: &str) -> Result<CloseTarget> {
    let key = NameKey::of(name)?;
    loop {
        let head = history.head()?;
        match target_at(history, &head, &key, name) {
            Err(Error::Stale(_)) if transact::moved_on(history, &head.op)? => {}
            target => return target,
        }
    }
}

fn target_at(history: &dyn History, head: &Head, key: &NameKey, name: &str) -> Result<CloseTarget> {
    let nodes = history.nodes();
    let holder = head.lanes.copy_named(nodes, key)?;
    let archived = head.lanes.archived_named(nodes, key)?;
    let mut unfinished = vec![];
    for &copy in &archived {
        if !head.lanes.retired(nodes, copy)?.is_empty() {
            unfinished.push(copy);
        }
    }
    Ok(match (holder, &unfinished[..]) {
        (Some(copy), []) | (None, &[copy]) => CloseTarget::Copy(copy),
        (None, []) => match archived[..] {
            [copy] => CloseTarget::Copy(copy),
            [] => return Err(Error::NotFound(format!("no copy was ever named {name:?}"))),
            _ => CloseTarget::Unclear { copies: archived },
        },
        (holder, _) => CloseTarget::Unclear { copies: holder.into_iter().chain(unfinished).collect() },
    })
}

/// Archives the copy, then prunes it once the archive is durable. An archive that stops is reported, as recorded but
/// pending or as never recorded, and nothing is pruned; running close again carries on from where it stopped.
pub fn close(
    history: &mut dyn History,
    backend: &mut dyn CopyBackend,
    copy: CopyId,
    options: PruneOptions,
) -> Result<PruneReport> {
    let report = Lanes::new(history, backend).archive(copy)?;
    let lane = lane_at(history, copy)?;
    if lane.state != LaneState::Archived {
        let Some(obstruction) = report.obstruction else {
            return Err(Error::Refused(format!("the archive of copy {copy} ended with the copy not archived")));
        };
        let recorded = lane.pending.as_ref().is_some_and(|p| p.kind == PendingKind::Archive);
        let archive = Some(if recorded {
            ArchiveOutcome::Pending(obstruction)
        } else {
            ArchiveOutcome::NotArchived(obstruction)
        });
        return Ok(PruneReport { copy, archive, found: report.found, generations: vec![] });
    }
    let mut pruned = prune(history, backend, copy, options)?;
    pruned.archive = Some(ArchiveOutcome::Archived);
    pruned.found.splice(0..0, report.found);
    Ok(pruned)
}
