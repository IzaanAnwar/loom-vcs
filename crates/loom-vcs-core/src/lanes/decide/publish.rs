//! Whether a copy may be published to now.
//!
//! A publish exchanges what is at the copy's name. It may run only when the lane is active, nothing is pending, and the
//! live generation is at the name by identity: otherwise the exchange would move something the lane does not know.

use super::{Found, Obstruction};
use crate::lanes::lane::{Lane, LaneState};

/// Slots tried for one new generation before the copy is left as it was and the occupants reported.
pub const BUILD_ATTEMPTS: usize = 3;
/// Lost compares, or builds made again because the change moved, before the publisher lock is taken and held until
/// the operation is recorded. The model checks the bound with this same value.
pub const LOST_BEFORE_LOCK: u32 = 3;

/// Checks a lane before an update. `at_name` is matched against the live generation, which counts as `Prior`.
pub fn check_ready(lane: &Lane, at_name: Found) -> Result<(), Obstruction> {
    if lane.state != LaneState::Active || lane.live.is_none() {
        return Err(Obstruction::NotActive);
    }
    if lane.pending.is_some() {
        return Err(Obstruction::PendingPublish);
    }
    match at_name {
        Found::Prior => Ok(()),
        Found::Absent => Err(Obstruction::RootMissing),
        Found::Next | Found::Foreign => Err(Obstruction::ForeignAtName),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanes::ids::{ChangeId, CopyId, GenId, TreeId};
    use crate::lanes::lane::{BackendKind, Binding, Gen, Pending, PendingKind};
    use crate::lanes::name_key::NameKey;

    fn lane(state: LaneState, pending: bool) -> Lane {
        let binding = Binding { backend: BackendKind::Memory, version: 1, bytes: Box::new([1]) };
        let live = Gen { id: GenId(1), binding: binding.clone(), seen: TreeId::new(&[1]).unwrap() };
        let pending = pending.then(|| Pending {
            kind: PendingKind::Update,
            slot: GenId(2),
            next: None,
            prior: Some(live.clone()),
        });
        Lane {
            id: CopyId(1),
            name_key: NameKey::of("a").unwrap(),
            place: binding,
            state,
            change: ChangeId::new(&[1]).unwrap(),
            live: Some(live),
            pending,
        }
    }

    #[test]
    fn only_an_active_lane_with_its_live_generation_at_the_name_is_ready() {
        assert_eq!(check_ready(&lane(LaneState::Active, false), Found::Prior), Ok(()));
        assert_eq!(check_ready(&lane(LaneState::Active, false), Found::Absent), Err(Obstruction::RootMissing));
        assert_eq!(check_ready(&lane(LaneState::Active, false), Found::Foreign), Err(Obstruction::ForeignAtName));
        assert_eq!(check_ready(&lane(LaneState::Active, true), Found::Prior), Err(Obstruction::PendingPublish));
        assert_eq!(check_ready(&lane(LaneState::Reserved, false), Found::Prior), Err(Obstruction::NotActive));
        assert_eq!(check_ready(&lane(LaneState::Archived, false), Found::Prior), Err(Obstruction::NotActive));
    }
}
