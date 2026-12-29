//! A person's way out of what no operation can finish: nothing is moved, entries loom did not make stay where they are,
//! and the pending publish is dropped.

use loom_vcs_core::Error;
use loom_vcs_core::lanes::backend::CopyBackend as _;
use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::engine::{Op, Step, Why};
use loom_vcs_core::lanes::history::History;
use loom_vcs_core::lanes::lane::LaneState;
use loom_vcs_core::lanes::memory::Outside;

use super::disk::Disk;
use super::fixture::{Store, run_to, text};

/// An update killed before its act, after which another process took the name and the build left its slot: recovery
/// finds nothing of loom's in either place and refuses. Abandoning archives the copy and frees its name; the entry at
/// the name stays there byte for byte, backed up and recorded.
fn a_publish_recovery_refuses_is_abandoned_and_the_entry_at_the_name_stays<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);
    run_to(&mut store.lanes().start(copy, Op::Update).unwrap(), Step::Act);
    let build = store.lane(copy).pending.and_then(|p| p.next).expect("an update names its build");
    store.outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    assert!(store.outside.move_away(&place, &build.binding).unwrap());
    let theirs = store.backend.entry_at_name(&place).unwrap().expect("their entry is at the name");

    let refused = store.lanes().update(copy).unwrap();
    assert_eq!(refused.obstruction, Some(Obstruction::ForeignAtName), "{refused:?}");
    assert!(store.lane(copy).pending.is_some(), "recovery leaves what it refuses");

    let report = store.lanes().abandon(copy).unwrap();
    let lane = store.lane(copy);
    assert_eq!((lane.state, lane.pending, lane.live), (LaneState::Archived, None, None));
    assert_eq!(store.backend.entry_at_name(&place).unwrap(), Some(theirs.clone()), "the entry is where it was");
    assert_eq!(store.read(copy, "theirs.txt").as_deref(), Some("theirs"), "byte for byte");
    let trees = store.history.trees();
    let backed_up = report.backups.iter().any(|b| {
        b.why == Why::Foreign
            && trees.file(&b.tree, "theirs.txt").unwrap().map(|f| text(f.bytes)).as_deref() == Some("theirs")
    });
    assert!(backed_up, "it is backed up, and the report says so: {report:?}");
    let lanes = store.history.head().unwrap().lanes;
    assert!(lanes.is_foreign(store.history.nodes(), copy, &theirs).unwrap(), "and recorded as foreign");
    let change = store.change.clone();
    assert_ne!(store.lanes().reserve("main", &change).unwrap(), copy, "the name is free for another copy");
}

/// Another process takes the slot an archive recorded, before the archive's rename, and recovery refuses to move the
/// copy. Abandoning drops the archive's publish and leaves the copy live at its name; the next archive takes a fresh
/// slot and closes it, and the entry stays in the slot it was put in.
#[test]
fn an_abandoned_archive_leaves_the_copy_live_for_the_next_archive() {
    let mut store = Store::<Outside>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    let live = store.lane(copy).live;
    run_to(&mut store.lanes().start(copy, Op::Archive).unwrap(), Step::Act);
    let slot = store.lane(copy).pending.expect("killed before the act").slot;
    store.outside.plant_slot(&place, slot, &[("held.txt", b"a process's file")]).unwrap();
    let refused = store.lanes().archive(copy).unwrap();
    assert_eq!(refused.obstruction, Some(Obstruction::ForeignInSlot), "{refused:?}");

    store.lanes().abandon(copy).unwrap();
    let lane = store.lane(copy);
    assert_eq!((lane.state, lane.pending, lane.live), (LaneState::Active, None, live));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"));

    let report = store.lanes().archive(copy).unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
    assert_eq!(store.lane(copy).state, LaneState::Archived);
    let held = store.outside.area_view(&place).unwrap().slots[&slot].clone();
    assert_eq!(store.read_generation(&held, "held.txt").as_deref(), Some("a process's file"), "kept in its slot");
    store.assert_no_leak(copy);
}

/// Abandoning is only for what no operation can finish: a copy at its name, or a publish recovery can finish, is
/// refused and left as it was.
fn what_an_operation_can_finish_is_never_abandoned<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    assert!(matches!(store.lanes().abandon(copy), Err(Error::Refused(_))), "a copy at its name");

    store.move_change(&[("a.txt", "2")]);
    run_to(&mut store.lanes().start(copy, Op::Update).unwrap(), Step::Check);
    let pending = store.lane(copy).pending;
    assert!(matches!(store.lanes().abandon(copy), Err(Error::Refused(_))), "a publish recovery finishes");
    assert_eq!(store.lane(copy).pending, pending);

    assert!(store.lanes().update(copy).unwrap().obstruction.is_none());
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
}

on_both_backends!(
    a_publish_recovery_refuses_is_abandoned_and_the_entry_at_the_name_stays,
    what_an_operation_can_finish_is_never_abandoned,
);
