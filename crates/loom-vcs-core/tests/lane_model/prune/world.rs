//! What other processes do between any two of loom's steps. They act by path from inside the generation, as a
//! process with its working directory there does, so moving the generation does not stop them.

use super::fs::{Kind, Obj};
use super::{
    Action, NAME_A, NAME_C, NAME_D, NAME_G, NAME_H, NAME_M, NAME_MF, NAME_P, NAME_X, OUT, PLANT, PLANTED, PRUNE, ROOT,
    SLOT, SLOTS, Seen, Spot, State, WRITTEN, Weakening,
};
use loom_vcs_core::lanes::decide::prune::State as Recorded;

/// Applies one event; false when it can do nothing here, so the checker does not count it.
pub fn act(s: &mut State, event: Action, weakening: Weakening) -> bool {
    match event {
        Action::Swap(spot) => {
            let Some(place) = spot_place(s, spot) else { return false };
            s.fs.exchange(place, (OUT, NAME_X))
        }
        Action::Plant => {
            let plant = s.fs.make(Kind::File { bytes: (PLANT, PLANT), ctime: s.clock, readable: true });
            s.fs.link(ROOT, NAME_P, plant)
        }
        Action::PlantInPrune => {
            let plant = s.fs.make(Kind::File { bytes: (PLANT, PLANT), ctime: s.clock, readable: true });
            s.fs.link(PRUNE, PLANTED, plant)
        }
        Action::Mount => {
            let mount = s.fs.make(Kind::Dir { mount: true });
            let file = s.fs.make(Kind::File { bytes: (PLANT, PLANT), ctime: s.clock, readable: true });
            s.fs.link(mount, NAME_MF, file);
            s.fs.fsync(mount);
            s.fs.link(ROOT, NAME_M, mount)
        }
        Action::MoveOut => {
            let from = match (s.fs.at(SLOTS, SLOT), s.fs.name_of(PRUNE, ROOT)) {
                (Some(ROOT), _) => (SLOTS, SLOT),
                (_, Some(name)) => (PRUNE, name),
                _ => return false,
            };
            s.fs.rename_exclusive(from, (OUT, NAME_G))
        }
        Action::HardLink => match s.fs.at(ROOT, NAME_A) {
            Some(file) if matches!(s.fs.kind(file), Kind::File { .. }) => s.fs.link(OUT, NAME_H, file),
            _ => false,
        },
        Action::Write(name) => {
            let Some(file) = by_path(s, name) else { return false };
            let (clock, value) = (s.clock, WRITTEN + s.writes);
            let Kind::File { bytes, ctime, .. } = s.fs.kind_mut(file) else { return false };
            (*bytes, *ctime) = ((value, value), clock);
            s.writes += 1;
            true
        }
        Action::LaneCapture => lane_capture(s, weakening),
        Action::Attempt | Action::Step | Action::Kill | Action::Cut { .. } | Action::Tick => {
            unreachable!("not an event")
        }
    }
}

fn spot_place(s: &State, spot: Spot) -> Option<(Obj, u8)> {
    Some(match spot {
        Spot::Slot => (SLOTS, SLOT),
        Spot::A => (ROOT, NAME_A),
        Spot::D => (ROOT, NAME_D),
        Spot::C => (s.fs.at(ROOT, NAME_D)?, NAME_C),
    })
}

/// The file at a path inside the generation, resolved now.
fn by_path(s: &State, name: u8) -> Option<Obj> {
    let file = match name {
        NAME_A => s.fs.at(ROOT, NAME_A)?,
        NAME_C => s.fs.at(s.fs.at(ROOT, NAME_D)?, NAME_C)?,
        _ => return None,
    };
    matches!(s.fs.kind(file), Kind::File { .. }).then_some(file)
}

/// A lane operation on the copy captures the generation while the prune holds only its own lock. It reads every
/// file at once, and infers deletions only while nothing was removed, as the record's state says.
fn lane_capture(s: &mut State, weakening: Weakening) -> bool {
    let Some(recorded) = s.record else { return false };
    let mut met = vec![];
    let mut dirs = vec![ROOT];
    while let Some(dir) = dirs.pop() {
        for name in s.fs.list(dir) {
            let obj = s.fs.at(dir, name).expect("listed");
            match s.fs.kind(obj) {
                Kind::Dir { mount: false } => dirs.push(obj),
                Kind::Dir { mount: true } => {}
                Kind::File { bytes, readable, .. } => {
                    met.push(name);
                    if readable {
                        s.stored.insert((obj, bytes));
                    }
                }
            }
        }
    }
    if recorded == Recorded::Retired || weakening == Weakening::LaneCaptureIgnoresState {
        let deleted: Vec<u8> = s.tree.iter().copied().filter(|p| !met.contains(p)).collect();
        s.false_deletion |= deleted.iter().any(|p| s.removed_by_loom.contains(p));
        for path in deleted {
            s.tree.remove(&path);
        }
    }
    s.tree.extend(met);
    if recorded != Recorded::Retired && s.run.is_some() {
        s.seen.insert(Seen::LaneCaptureDuringWalk);
    }
    true
}
