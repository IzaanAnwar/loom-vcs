//! The model's lane as the library's `Lane`, so the library's own checks judge it.

use loom_vcs_core::lanes::ids::{ChangeId, CopyId, GenId, TreeId};
use loom_vcs_core::lanes::lane::{self, BackendKind, Binding, Gen, Lane};
use loom_vcs_core::lanes::name_key::NameKey;

use super::world::{self, LaneState, Recorded};

pub fn as_lane(model: &world::Lane) -> Lane {
    Lane {
        id: CopyId(1),
        name_key: NameKey::of("copy").expect("a valid name"),
        place: binding(0),
        state: match model.state {
            LaneState::Reserved => lane::LaneState::Reserved,
            LaneState::Active => lane::LaneState::Active,
            LaneState::Archived => lane::LaneState::Archived,
        },
        change: ChangeId::new(&[1]).expect("an id"),
        live: model.live.map(as_gen),
        pending: model.pending.as_ref().map(|p| lane::Pending {
            kind: p.kind,
            slot: GenId(p.slot.into()),
            next: p.next.map(as_gen),
            prior: p.prior.map(as_gen),
        }),
    }
}

fn as_gen((number, seen): Recorded) -> Gen {
    Gen { id: GenId(number.into()), binding: binding(number), seen: TreeId::new(&[seen]).expect("an id") }
}

fn binding(number: u8) -> Binding {
    Binding { backend: BackendKind::Memory, version: 1, bytes: Box::new([number]) }
}
