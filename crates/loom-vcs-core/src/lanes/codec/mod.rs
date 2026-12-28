//! The lane format: how lanes, retired generations and foreign entries are stored.
//!
//! Every record starts with the format version. A store written by a newer loom is refused rather than misread, and
//! nothing in it is changed.

mod bytes;

pub(crate) use self::bytes::{Reader, Writer};

use super::decide::prune::State as PruneState;
use super::ids::{ChangeId, CopyId, GenId, TreeId};
use super::lane::{BackendKind, Binding, Gen, Lane, LaneState, Pending, PendingKind, Retired};
use super::name_key::NameKey;
use crate::{Error, Result};

/// The lane format this loom writes and reads.
pub const LANE_FORMAT: u8 = 1;

pub fn encode_lane(lane: &Lane) -> Result<Vec<u8>> {
    let mut w = header();
    w.u64(lane.id.0).bytes(lane.name_key.as_str().as_bytes());
    put_binding(&mut w, &lane.place);
    w.u8(lane_state_code(lane.state)).bytes(lane.change.as_bytes());
    put_optional_gen(&mut w, lane.live.as_ref());
    match &lane.pending {
        None => w.u8(0),
        Some(p) => {
            w.u8(1).u8(pending_code(p.kind)).u64(p.slot.0);
            put_optional_gen(&mut w, p.next.as_ref());
            put_optional_gen(&mut w, p.prior.as_ref());
            &mut w
        }
    };
    w.finish()
}

pub fn decode_lane(bytes: &[u8]) -> Result<Lane> {
    let mut r = open(bytes, "a lane record")?;
    let id = CopyId(r.u64()?);
    let name = String::from_utf8(r.bytes()?.to_vec()).map_err(|_| r.corrupt("its name is not UTF-8"))?;
    let name_key = NameKey::from_folded(name)?;
    let place = get_binding(&mut r)?;
    let state_code = r.u8()?;
    let state = lane_state(&r, state_code)?;
    let change = ChangeId::new(r.bytes()?)?;
    let live = get_optional_gen(&mut r)?;
    let pending = match r.u8()? {
        0 => None,
        1 => {
            let kind_code = r.u8()?;
            let kind = pending_kind(&r, kind_code)?;
            let slot = GenId(r.u64()?);
            Some(Pending { kind, slot, next: get_optional_gen(&mut r)?, prior: get_optional_gen(&mut r)? })
        }
        n => return Err(r.corrupt(&format!("pending marker {n}"))),
    };
    r.end()?;
    Ok(Lane { id, name_key, place, state, change, live, pending })
}

pub fn encode_retired(retired: &Retired) -> Result<Vec<u8>> {
    let mut w = header();
    put_gen(&mut w, &retired.generation);
    w.u64(retired.slot.0);
    match &retired.change {
        None => w.u8(0),
        Some(change) => w.u8(1).bytes(change.as_bytes()),
    };
    w.u8(match retired.prune {
        PruneState::Retired => 0,
        PruneState::Removing => 1,
        PruneState::RootRemoving => 2,
    });
    w.bytes(retired.last_capture.as_bytes());
    w.finish()
}

pub fn decode_retired(bytes: &[u8]) -> Result<Retired> {
    let mut r = open(bytes, "a retired generation")?;
    let generation = get_gen(&mut r)?;
    let slot = GenId(r.u64()?);
    let change = match r.u8()? {
        0 => None,
        1 => Some(ChangeId::new(r.bytes()?)?),
        n => return Err(r.corrupt(&format!("change marker {n}"))),
    };
    let prune = match r.u8()? {
        0 => PruneState::Retired,
        1 => PruneState::Removing,
        2 => PruneState::RootRemoving,
        n => return Err(r.corrupt(&format!("prune state {n}"))),
    };
    let last_capture = TreeId::new(r.bytes()?)?;
    r.end()?;
    Ok(Retired { generation, slot, change, prune, last_capture })
}

pub fn encode_binding(binding: &Binding) -> Result<Vec<u8>> {
    let mut w = header();
    put_binding(&mut w, binding);
    w.finish()
}

pub fn decode_binding(bytes: &[u8]) -> Result<Binding> {
    let mut r = open(bytes, "a foreign entry")?;
    let binding = get_binding(&mut r)?;
    r.end()?;
    Ok(binding)
}

fn header() -> Writer {
    let mut w = Writer::default();
    w.u8(LANE_FORMAT);
    w
}

fn open<'a>(bytes: &'a [u8], what: &'static str) -> Result<Reader<'a>> {
    let mut r = Reader::new(bytes, what);
    match r.u8()? {
        LANE_FORMAT => Ok(r),
        older if older < LANE_FORMAT => Err(Error::Refused(format!(
            "{what} is in lane format {older}, older than this loom's format {LANE_FORMAT}; it is left unchanged"
        ))),
        newer => Err(Error::Refused(format!(
            "{what} is in lane format {newer}, and this loom reads only format {LANE_FORMAT}; it is left unchanged"
        ))),
    }
}

fn put_binding(w: &mut Writer, b: &Binding) {
    let kind = match b.backend {
        BackendKind::Directory => 1,
        BackendKind::Memory => 2,
    };
    w.u8(kind).u16(b.version).bytes(&b.bytes);
}

fn get_binding(r: &mut Reader<'_>) -> Result<Binding> {
    let backend = match r.u8()? {
        1 => BackendKind::Directory,
        2 => BackendKind::Memory,
        n => return Err(r.corrupt(&format!("backend {n}"))),
    };
    Ok(Binding { backend, version: r.u16()?, bytes: r.bytes()?.into() })
}

fn put_gen(w: &mut Writer, g: &Gen) {
    w.u64(g.id.0);
    put_binding(w, &g.binding);
    w.bytes(g.seen.as_bytes());
}

fn get_gen(r: &mut Reader<'_>) -> Result<Gen> {
    let id = GenId(r.u64()?);
    let binding = get_binding(r)?;
    Ok(Gen { id, binding, seen: TreeId::new(r.bytes()?)? })
}

fn put_optional_gen(w: &mut Writer, g: Option<&Gen>) {
    match g {
        None => {
            w.u8(0);
        }
        Some(g) => {
            w.u8(1);
            put_gen(w, g);
        }
    }
}

fn get_optional_gen(r: &mut Reader<'_>) -> Result<Option<Gen>> {
    match r.u8()? {
        0 => Ok(None),
        1 => Ok(Some(get_gen(r)?)),
        n => Err(r.corrupt(&format!("generation marker {n}"))),
    }
}

fn lane_state_code(s: LaneState) -> u8 {
    match s {
        LaneState::Reserved => 1,
        LaneState::Active => 2,
        LaneState::Archived => 3,
    }
}

fn lane_state(r: &Reader<'_>, code: u8) -> Result<LaneState> {
    match code {
        1 => Ok(LaneState::Reserved),
        2 => Ok(LaneState::Active),
        3 => Ok(LaneState::Archived),
        n => Err(r.corrupt(&format!("lane state {n}"))),
    }
}

fn pending_code(k: PendingKind) -> u8 {
    match k {
        PendingKind::Create => 1,
        PendingKind::Update => 2,
        PendingKind::Archive => 3,
    }
}

fn pending_kind(r: &Reader<'_>, code: u8) -> Result<PendingKind> {
    match code {
        1 => Ok(PendingKind::Create),
        2 => Ok(PendingKind::Update),
        3 => Ok(PendingKind::Archive),
        n => Err(r.corrupt(&format!("pending kind {n}"))),
    }
}

#[cfg(test)]
mod tests;
