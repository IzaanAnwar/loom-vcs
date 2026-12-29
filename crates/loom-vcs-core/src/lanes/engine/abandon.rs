//! A person's way out of what no operation can finish: a pending publish that recovery refuses, or a copy whose live
//! generation is no longer at its name. It moves nothing. Every entry loom did not make, at the name or in the area,
//! is captured into a backup, recorded and left where it is; a generation of loom's is retired only where it is found
//! by identity, in the slot the pending record names.

use super::run::retire;
use super::{Backup, Report, Why, area, lane_at, transact};
use crate::lanes::backend::CopyBackend;
use crate::lanes::decide::Found;
use crate::lanes::decide::recovery::{self, Recovery};
use crate::lanes::history::History;
use crate::lanes::ids::CopyId;
use crate::lanes::lane::LaneState;
use crate::{Error, Result};

/// Drops the copy's pending publish, if any, once recovery would refuse it. A generation of loom's at the name stays
/// the live one, for an archive to close; with none there, the copy is archived and its name is free again.
pub(super) fn abandon(history: &mut dyn History, backend: &mut dyn CopyBackend, copy: CopyId) -> Result<Report> {
    let place = lane_at(history, copy)?.place;
    let _lock = backend.lock_copy(&place, None)?;
    let mut report = Report::default();
    for found in area::sweep(history, backend, copy)? {
        if let Some(tree) = &found.backup {
            report.backups.push(Backup { tree: tree.clone(), why: Why::Foreign });
        }
        report.found.push(found);
    }
    let lane = lane_at(history, copy)?;
    if lane.state == LaneState::Archived {
        return Err(Error::Refused(format!("copy {copy} is archived")));
    }
    let (at_name, in_slot) = match &lane.pending {
        Some(pending) => {
            let evidence = backend.observe(&place, pending)?;
            if !matches!(recovery::decide(pending.kind, evidence), Recovery::Refuse(_)) {
                return Err(Error::Refused(format!(
                    "recovery can finish the pending publish of copy {copy}: run the operation again"
                )));
            }
            (evidence.at_name, evidence.in_slot)
        }
        None => (backend.observe_name(&place, lane.live.as_ref())?, Found::Absent),
    };
    if lane.pending.is_none() && at_name == Found::Prior {
        return Err(Error::Refused(format!("copy {copy} is at its name: archive it")));
    }
    if at_name == Found::Foreign
        && let Some(entry) = backend.entry_at_name(&place)?
        && let Some(tree) = area::record(history, backend, copy, &entry)?
    {
        report.backups.push(Backup { tree, why: Why::Foreign });
    }
    transact::save(history, |c| {
        let mut lane = c.lane(copy)?;
        if let Some(pending) = lane.pending.take() {
            let in_place = match in_slot {
                Found::Next => pending.next.as_ref(),
                Found::Prior => pending.prior.as_ref(),
                Found::Absent | Found::Foreign => None,
            };
            if let Some(generation) = in_place {
                c.lanes.put_retired(c.nodes, copy, &retire(generation, pending.slot, &lane))?;
            }
            if at_name == Found::Next {
                lane.live = pending.next;
            }
        }
        if !matches!(at_name, Found::Next | Found::Prior) {
            lane.state = LaneState::Archived;
            lane.live = None;
        }
        c.put(&lane)
    })?;
    Ok(report)
}
