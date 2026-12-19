//! Runs stopped between steps, and other processes acting between them.

use loom_vcs_core::lanes::backend::CopyBackend;
use loom_vcs_core::lanes::decide::area::{AreaEntry, Logged};
use loom_vcs_core::lanes::decide::{Found, Obstruction};
use loom_vcs_core::lanes::engine::{Op, Step};
use loom_vcs_core::lanes::history::History;
use loom_vcs_core::lanes::ids::{CopyId, GenId};
use loom_vcs_core::lanes::lane::LaneState;

use super::fixture::{Store, run_to, text};

/// Runs `op` for `steps` steps, then stops it as a kill would. Returns whether it ended first.
fn stop_after(store: &mut Store, copy: CopyId, op: Op, steps: usize) -> bool {
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, op).unwrap();
    (0..steps).any(|_| run.step().unwrap().is_some())
}

#[test]
fn an_update_stopped_after_any_step_is_finished_by_the_next_one() {
    for steps in 0.. {
        let mut store = Store::with(&[("a.txt", "1")]);
        let copy = store.create("main");
        store.write(copy, "mine.txt", "edit");
        store.move_change(&[("a.txt", "2")]);
        let ended = stop_after(&mut store, copy, Op::Update, steps);

        let report = store.lanes().update(copy).unwrap();
        assert_eq!(report.obstruction, None, "stopped after {steps} steps");
        assert_eq!(store.lane(copy).pending, None);
        assert_eq!(store.at_name(copy), Found::Prior, "the live generation is at the name");
        assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"), "stopped after {steps} steps");
        assert_eq!(store.read(copy, "mine.txt").as_deref(), Some("edit"));
        assert_eq!(store.change_file("mine.txt").as_deref(), Some("edit"));
        store.assert_no_leak(copy);
        if ended {
            break;
        }
    }
}

#[test]
fn a_create_or_an_archive_stopped_after_any_step_is_finished_by_the_next_one() {
    for steps in 0.. {
        let mut store = Store::with(&[("a.txt", "1")]);
        let change = store.change.clone();
        let copy = store.lanes().create("main", &change).map(|(copy, _)| copy).unwrap();
        let ended = stop_after(&mut store, copy, Op::Archive, steps);
        let report = store.lanes().archive(copy).unwrap();
        assert_eq!(report.obstruction, None, "stopped after {steps} steps");
        assert_eq!(store.lane(copy).state, LaneState::Archived, "stopped after {steps} steps");
        assert_eq!(store.read(copy, "a.txt"), None);
        store.assert_no_leak(copy);
        if ended {
            break;
        }
    }
    for steps in 0.. {
        let mut store = Store::with(&[("a.txt", "1")]);
        let change = store.change.clone();
        let copy = store.lanes().reserve("main", &change).unwrap();
        let ended = stop_after(&mut store, copy, Op::Create, steps);
        let report = store.lanes().start(copy, Op::Create).unwrap().finish().unwrap();
        assert_eq!(report.obstruction, None, "stopped after {steps} steps");
        assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"));
        if ended {
            break;
        }
    }
}

#[test]
fn the_operation_itself_runs_after_the_publish_it_recovers() {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2")]);
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Act);
    drop(run);

    store.move_change(&[("a.txt", "3")]);
    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, None);
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("3"), "the recovered publish, then the update itself");
    store.assert_no_leak(copy);
}

#[test]
fn a_name_taken_before_the_update_is_never_moved_and_stops_the_copy() {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    store.move_change(&[("a.txt", "2")]);

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName));
    assert_eq!(store.at_name(copy), Found::Foreign);
}

#[test]
fn a_name_taken_during_the_publish_is_swapped_back_and_the_built_generation_retires() {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Act);
    outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    let report = run.finish().unwrap();

    assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName));
    assert!(!report.published);
    assert_eq!(store.at_name(copy), Found::Foreign, "the foreign entry is back at the name");
    assert_eq!(store.lane(copy).pending, None);
    store.assert_no_leak(copy);
}

#[test]
fn entries_planted_in_the_area_are_kept_backed_up_and_never_reused_as_a_slot() {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Build);
    for n in 1..=4 {
        outside.plant_slot(&place, GenId(n), &[("held.txt", b"a process's file")]).unwrap();
    }
    let report = run.finish().unwrap();
    assert!(report.published, "{report:?}");
    assert!(store.lane(copy).live.unwrap().id > GenId(4), "the build skipped every occupied slot");

    let report = store.lanes().update(copy).unwrap();
    assert!(report.foreign.len() >= 3, "planted entries are reported: {report:?}");
    let trees = store.history.trees();
    let held = store.history.backups().iter().filter_map(|tree| trees.file(tree, "held.txt").unwrap().map(text));
    assert_eq!(held.count(), report.foreign.len(), "each planted entry is backed up");
}

/// Another process takes the fresh slot an archive recorded, before the archive's rename: the copy stays at its
/// name, and the entry is kept, backed up once and reported by every run until a person clears the slot.
#[test]
fn an_entry_planted_in_the_slot_an_archive_names_is_kept_backed_up_and_reported() {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;

    run_to(&mut store.lanes().start(copy, Op::Archive).unwrap(), Step::Act);
    let slot = store.lane(copy).pending.unwrap().slot;
    store.outside.plant_slot(&place, slot, &[("held.txt", b"a process's file")]).unwrap();
    let first = store.lanes().archive(copy).unwrap();

    let second = store.lanes().archive(copy).unwrap();
    for report in [&first, &second] {
        assert_eq!(report.obstruction, Some(Obstruction::ForeignInSlot), "{report:?}");
        assert_eq!(report.foreign.len(), 1, "reported by every run while the archive names its slot: {report:?}");
    }
    let trees = store.history.trees();
    let held = store.history.backups().iter().filter(|t| trees.file(t, "held.txt").unwrap().is_some()).count();
    assert_eq!(held, 1, "and backed up once");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"), "the copy is still at its name");
}

#[test]
fn a_build_replaced_after_the_area_was_listed_is_not_removed() {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);
    let mut lanes = store.lanes();
    run_to(&mut lanes.start(copy, Op::Update).unwrap(), Step::WritePending);
    let items = store.backend.area(&place).unwrap();
    let build = items.iter().find(|i| matches!(i.entry, AreaEntry::Slot { logged: Logged::SameIdentity, .. })).unwrap();
    let AreaEntry::Slot { generation, .. } = build.entry else { unreachable!() };

    store.outside.replace_slot(&place, generation, &[("theirs.txt", b"theirs")]).unwrap();
    store.backend.remove_build(&place, generation, &build.binding).unwrap();
    let after = store.backend.area(&place).unwrap();
    assert!(after.iter().any(|i| matches!(i.entry, AreaEntry::Slot { generation: g, .. } if g == generation)));
}

/// An update leaves the replaced generation in the slot of the one now at the name, so an archive that moved the copy
/// into its own generation's slot would meet it. Each archive takes a number never used before.
#[test]
fn an_archive_after_an_update_moves_the_copy_into_a_fresh_slot() {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let live = store.lane(copy).live.unwrap();
    let replaced = store.retired(copy).remove(0);
    assert_eq!(replaced.slot, live.id, "the replaced generation sits in the slot the live one was built in");

    let report = store.lanes().archive(copy).unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
    assert_eq!(store.lane(copy).state, LaneState::Archived);
    let retired = store.retired(copy);
    let archived = retired.iter().find(|r| r.generation.id == live.id).expect("the archived generation retired");
    assert!(archived.slot > live.id, "a fresh slot: {}", archived.slot);
    store.assert_no_leak(copy);
}
