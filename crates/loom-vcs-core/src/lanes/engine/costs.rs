//! What a copy's retired generations hold on disk, for a person deciding whether to prune.

use crate::lanes::backend::{CopyBackend, Located, Size};
use crate::lanes::decide::prune::{Location, State as PruneState};
use crate::lanes::history::History;
use crate::lanes::ids::{CopyId, GenId};
use crate::{Error, Result};

/// One retired generation's cost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cost {
    pub generation: GenId,
    pub state: PruneState,
    pub location: Location,
    /// Where it is, for a person to look; empty when it is nowhere loom keeps generations.
    pub at: String,
    /// `None` when it is nowhere loom keeps generations.
    pub size: Option<Size>,
}

/// Each retired generation of the copy, oldest first, with where it is and what it holds. Takes no lock: a prune
/// running beside it may move or free a generation between the record and the look, which the next call shows. The lane
/// and its retired generations are read from one head, so they belong to one operation.
pub fn costs(history: &dyn History, backend: &mut dyn CopyBackend, copy: CopyId) -> Result<Vec<Cost>> {
    let head = history.head()?;
    let lane = head.lanes.lane(history.nodes(), copy)?.ok_or_else(|| Error::NotFound(format!("copy {copy}")))?;
    let retired = head.lanes.retired(history.nodes(), copy)?;
    retired
        .into_iter()
        .map(|retired| {
            let Located { location, at, .. } = backend.locate(&lane.place, &retired)?;
            let size = match location {
                Location::Nowhere => None,
                Location::Slot | Location::Prune { .. } => Some(backend.size(&retired.generation)?),
            };
            Ok(Cost { generation: retired.generation.id, state: retired.prune, location, at, size })
        })
        .collect()
}
