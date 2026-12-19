//! Publishing while other writers move the change and other processes take slots.

use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::engine::{Op, Step, Why};
use loom_vcs_core::lanes::history::ChangeTree;
use loom_vcs_core::lanes::ids::GenId;

use super::fixture::{Store, TestHistory, run_to};

/// Another copy of the same change saves an edit after this copy chose the tree to build, before it recorded the
/// publish: this copy builds again, so it never publishes a tree the change already moved past.
fn a_change_another_copy_moves_during_the_build_is_built_again<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2")]);
    let theirs = store.tree(&[("a.txt", "2"), ("b.txt", "from another copy")]);
    let change = store.change.clone();
    store.history.race(&change, ChangeTree::One(theirs));

    let report = store.lanes().update(copy).unwrap();
    assert!(report.published && report.obstruction.is_none(), "{report:?}");
    assert_eq!(store.read(copy, "b.txt").as_deref(), Some("from another copy"));
    store.assert_no_leak(copy);
}

/// A change that keeps moving cannot starve the copy: after a few rebuilds the publisher lock holds it still.
fn a_change_that_keeps_moving_is_published_after_a_bounded_number_of_rebuilds<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2")]);
    let change = store.change.clone();
    for n in 0..10 {
        let tree = store.tree(&[("a.txt", &format!("moved {n}"))]);
        store.history.race(&change, ChangeTree::One(tree));
    }

    let report = store.lanes().update(copy).unwrap();
    assert!(report.published && report.obstruction.is_none(), "{report:?}");
    assert!(store.read(copy, "a.txt").unwrap().starts_with("moved"), "a tree the change moved to is published");
    store.lanes().update(copy).unwrap();
    assert_eq!(store.read(copy, "a.txt"), store.change_file("a.txt"), "once the races end, the copy catches up");
    store.assert_no_leak(copy);
}

/// Every slot loom tries for the next generation is taken: the copy is left as it was, and the occupants reported.
fn slots_taken_by_another_process_leave_the_copy_as_it_was<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let report = {
        let mut lanes = store.lanes();
        let mut run = lanes.start(copy, Op::Update).unwrap();
        run_to(&mut run, Step::Build);
        for n in 1..=64 {
            outside.plant_slot(&place, GenId(n), &[("theirs.txt", b"theirs")]).unwrap();
        }
        run.finish().unwrap()
    };
    assert_eq!(report.obstruction, Some(Obstruction::SlotTaken), "{report:?}");
    assert!(report.found.len() >= 3, "the occupants are reported by the operation that met them: {report:?}");
    assert_eq!(report.backups.len(), report.found.len(), "each backed up, and the report says so");
    assert!(report.backups.iter().all(|b| b.why == Why::Foreign));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"));
    assert!(store.lane(copy).pending.is_none());
    let trees = store.history.trees();
    let backed_up = store.history.backups().iter().filter(|t| trees.file(t, "theirs.txt").unwrap().is_some()).count();
    assert!(backed_up >= 3, "and backed up: {backed_up}");
}

crate::on_both_histories!(
    a_change_another_copy_moves_during_the_build_is_built_again,
    a_change_that_keeps_moving_is_published_after_a_bounded_number_of_rebuilds,
    slots_taken_by_another_process_leave_the_copy_as_it_was,
);
