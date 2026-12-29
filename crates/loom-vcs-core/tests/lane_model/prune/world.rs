//! What other processes do between any two of loom's steps. They act by path from inside the generation, as a
//! process with its working directory there does, so moving the generation does not stop them.

use super::fs::{Bytes, Kind, Name, Obj};
use super::{
    A, Action, Class, NAME_A, NAME_C, NAME_D, NAME_E, NAME_G, NAME_H, NAME_I, NAME_M, NAME_MF, NAME_P, NAME_X, OUT,
    PLANT, PLANTED, PRUNE, PruneModel, ROOT, SLOT, SLOTS, Seen, Spot, State, WRITTEN, Weakening, class,
};
use loom_vcs_core::lanes::decide::prune::State as Recorded;

/// Applies one event; false when it can do nothing here, so the checker does not count it.
pub fn act(s: &mut State, event: Action, model: &PruneModel) -> bool {
    if model.stamps_count_writes() && matches!(event, Action::Plant | Action::PlantInPrune | Action::Write(_)) {
        s.clock += 1;
    }
    match event {
        Action::Swap(spot) => {
            let Some(place) = spot_place(s, spot) else { return false };
            let outside = if spot == Spot::Root { (OUT, NAME_E) } else { (OUT, NAME_X) };
            s.fs.exchange(place, outside)
        }
        Action::Acquire => !std::mem::replace(&mut s.held, true),
        // A directory that was removed takes no new entry, even from a process whose working directory it was.
        Action::Plant | Action::Mount if root_removed(s) => false,
        Action::Plant => {
            let plant = s.fs.make(Kind::File { bytes: (PLANT, PLANT), ctime: s.clock, readable: true });
            s.versions.insert((plant, (PLANT, PLANT)));
            s.fs.link(ROOT, NAME_P, plant)
        }
        Action::PlantInPrune => {
            let plant = s.fs.make(Kind::File { bytes: (PLANT, PLANT), ctime: s.clock, readable: true });
            s.versions.insert((plant, (PLANT, PLANT)));
            s.fs.link(PRUNE, PLANTED, plant)
        }
        Action::Mount => {
            let mount = s.fs.make(Kind::Dir { mount: true });
            let file = s.fs.make(Kind::File { bytes: (PLANT, PLANT), ctime: s.clock, readable: true });
            s.versions.insert((file, (PLANT, PLANT)));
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
            s.visible.insert((file, (value, value)));
            s.versions.insert((file, (value, value)));
            true
        }
        // Through the mapping, wherever `a` is now, and with no stamp moved.
        Action::HiddenWrite => {
            let value = WRITTEN + s.writes;
            let Kind::File { bytes, .. } = s.fs.kind_mut(A) else { return false };
            *bytes = (value, value);
            s.writes += 1;
            s.versions.insert((A, (value, value)));
            s.hidden_writes.insert(value);
            true
        }
        Action::OtherKernelWrite => {
            let value = WRITTEN + s.writes;
            let Kind::File { bytes, .. } = s.fs.kind_mut(A) else { return false };
            *bytes = (value, value);
            s.writes += 1;
            s.remote = true;
            s.versions.insert((A, (value, value)));
            s.hidden_writes.insert(value);
            true
        }
        Action::LoseRecord => {
            s.records.clear();
            s.record_lost = true;
            true
        }
        Action::LaneCapture if model.replay.is_some() => {
            if !lane_begin(s, model.weakening) {
                return false;
            }
            lane_step(s, model.weakening);
            lane_step(s, model.weakening);
            true
        }
        Action::LaneCapture => lane_begin(s, model.weakening),
        Action::Attempt
        | Action::Step
        | Action::LaneStep
        | Action::Kill
        | Action::Cut { .. }
        | Action::Tick
        | Action::AcquireHidden
        | Action::Release
        | Action::Share => unreachable!("not an event"),
    }
}

fn root_removed(s: &State) -> bool {
    [SLOTS, PRUNE, OUT].into_iter().all(|dir| s.fs.name_of(dir, ROOT).is_none())
}

fn spot_place(s: &State, spot: Spot) -> Option<(Obj, u8)> {
    Some(match spot {
        Spot::Slot => (SLOTS, SLOT),
        Spot::A => (ROOT, NAME_A),
        Spot::D => (ROOT, NAME_D),
        Spot::C => (s.fs.at(ROOT, NAME_D)?, NAME_C),
        Spot::Root => (PRUNE, s.fs.name_of(PRUNE, ROOT)?),
    })
}

/// The file at a path inside the generation, resolved now.
fn by_path(s: &State, name: u8) -> Option<Obj> {
    let file = match name {
        NAME_A => s.fs.at(ROOT, NAME_A)?,
        NAME_C => s.fs.at(s.fs.at(ROOT, NAME_D)?, NAME_C)?,
        NAME_I => s.fs.at(ROOT, NAME_I)?,
        _ => return None,
    };
    matches!(s.fs.kind(file), Kind::File { .. }).then_some(file)
}

/// A lane operation on the copy captures the generation while the prune holds only its own lock: it picks its mode
/// from the record's state, reads every file, and saves. It infers deletions only while nothing was removed, which it
/// checks again when it saves, since a prune may have begun removing since it looked.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LaneCapture {
    Begun { whole: bool },
    Read { whole: bool, met: Vec<u8>, read: Vec<(Obj, Name, Bytes)> },
}

pub fn lane_begin(s: &mut State, weakening: Weakening) -> bool {
    let Some(recorded) = s.record else { return false };
    if s.lane.is_some() {
        return false;
    }
    let whole = recorded == Recorded::Retired || weakening == Weakening::LaneCaptureIgnoresState;
    s.lane = Some(LaneCapture::Begun { whole });
    true
}

/// The lane operation's next step: its read, then its save.
pub fn lane_step(s: &mut State, weakening: Weakening) {
    match s.lane.take().expect("a lane capture is running") {
        LaneCapture::Begun { whole } => {
            let (met, read) = read_all(s);
            s.lane = Some(LaneCapture::Read { whole, met, read });
        }
        LaneCapture::Read { whole, met, read } => {
            let Some(recorded) = s.record else { return };
            let checks = !matches!(weakening, Weakening::LaneCaptureIgnoresState | Weakening::NoLaneSaveCheck);
            if whole && checks && recorded != Recorded::Retired {
                return;
            }
            let save = s.last_capture + 1;
            let mut changed = false;
            for (obj, name, bytes) in read {
                s.stored.insert((obj, bytes));
                changed |= save_in_change(s, name, bytes, save);
            }
            if whole {
                let deleted: Vec<u8> = s.tree.iter().copied().filter(|p| !met.contains(p)).collect();
                s.false_deletion |= deleted.iter().any(|p| s.removed_by_loom.contains(p));
                for path in deleted {
                    s.tree.remove(&path);
                    changed |= s.change.remove(&path).is_some();
                }
            }
            if changed {
                s.last_capture = save;
            }
            s.tree.extend(met);
            if recorded != Recorded::Retired && s.run.is_some() {
                s.seen.insert(Seen::LaneCaptureDuringWalk);
            }
        }
    }
}

/// Saves `bytes` at `name` in the change as the save numbered `save`; false when the change held them already, so a
/// capture that read nothing new leaves the record's last capture as it was, as an unchanged tree does.
pub fn save_in_change(s: &mut State, name: Name, bytes: Bytes, save: u8) -> bool {
    if s.change.get(&name).is_some_and(|(now, _)| *now == bytes) {
        return false;
    }
    s.change.insert(name, (bytes, save));
    true
}

/// Every readable file under the root, on the root's mount, that goes into the change.
fn read_all(s: &State) -> (Vec<u8>, Vec<(Obj, Name, Bytes)>) {
    let (mut met, mut read) = (vec![], vec![]);
    let mut dirs = vec![ROOT];
    while let Some(dir) = dirs.pop() {
        for name in s.fs.list(dir) {
            let obj = s.fs.at(dir, name).expect("listed");
            match s.fs.kind(obj) {
                Kind::Dir { mount: false } => dirs.push(obj),
                Kind::Dir { mount: true } => {}
                Kind::File { .. } if class(name) != Class::Change => {}
                Kind::File { bytes, readable, .. } => {
                    met.push(name);
                    if readable {
                        read.push((obj, name, bytes));
                    }
                }
            }
        }
    }
    (met, read)
}
