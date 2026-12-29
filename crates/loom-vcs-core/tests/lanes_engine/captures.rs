//! Captures reach the change they belong to: through divergence, and from retired generations at every operation.

use loom_vcs_core::lanes::backend::CopyBackend;
use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::engine::{self, Disposition, Kept, Op, PruneOptions, Report, Step, Why};
use loom_vcs_core::lanes::history::ChangeTree;
use loom_vcs_core::lanes::ids::{CopyId, TreeId};
use loom_vcs_core::lanes::lane::Binding;
use loom_vcs_core::lanes::memory::{Act, During};

use super::fixture::{Store, TestHistory, run_to, text};

fn change_tree<H: TestHistory>(store: &Store<H>) -> ChangeTree {
    let head = store.history.head().unwrap();
    store.history.change_tree(&head, &store.change).unwrap()
}

/// An edit saved while the change has several visible commits waits in the copy, and reaches the change once a person
/// picks one, even when the pick is the tree the copy last saw.
fn an_edit_made_during_divergence_reaches_the_change_once_it_is_resolved<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let original = change_tree(&store);
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Divergent);
    store.write(copy, "a.txt", "mine");

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ChangeDivergent));
    store.history.set_change(&change, original);
    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, None);
    assert_eq!(store.change_file("a.txt").as_deref(), Some("mine"));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("mine"));
}

fn divergent_backups(report: &Report) -> Vec<TreeId> {
    report.backups.iter().filter(|b| b.why == Why::ChangeDivergent).map(|b| b.tree.clone()).collect()
}

/// While the change is divergent every operation captures the copy again from the same base. A capture is backed up
/// when it holds what no backup holds yet: two edits in one divergence give two backups, and an operation with no new
/// edit gives none.
fn each_new_edit_during_divergence_is_backed_up_once<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Divergent);

    store.write(copy, "b.txt", "first");
    let first = store.lanes().update(copy).unwrap();
    store.write(copy, "b.txt", "second");
    let second = store.lanes().update(copy).unwrap();
    let again = store.lanes().update(copy).unwrap();

    assert_eq!(divergent_backups(&first).len(), 1, "{first:?}");
    assert_eq!(divergent_backups(&second).len(), 1, "{second:?}");
    assert_ne!(divergent_backups(&first), divergent_backups(&second));
    assert!(divergent_backups(&again).is_empty(), "nothing new to back up: {again:?}");
    let trees = store.history.trees();
    let held = |bytes: &str| {
        let holds =
            |tree: &&TreeId| trees.file(tree, "b.txt").unwrap().map(|f| text(f.bytes)).as_deref() == Some(bytes);
        store.history.backups().iter().filter(holds).count()
    };
    assert_eq!((held("first"), held("second")), (1, 1), "each edit is in one backup");
}

/// A write into a retired generation after the update that retired it reaches the change at the next operation,
/// even one with nothing else to publish, and even when the window capture never ran.
fn a_late_write_into_a_retired_generation_reaches_the_change_at_the_next_update<H: TestHistory>() {
    for stop_before_window in [false, true] {
        let mut store = Store::<H>::with(&[("a.txt", "1")]);
        let copy = store.create("main");
        let old = store.lane(copy).live.unwrap().binding;
        store.move_change(&[("a.txt", "2")]);
        {
            let mut lanes = store.lanes();
            let mut run = lanes.start(copy, Op::Update).unwrap();
            if stop_before_window {
                run_to(&mut run, Step::WindowCapture);
            } else {
                run.finish().unwrap();
            }
        }
        store.outside.write(&old, "late.txt", Some(b"late")).unwrap();

        store.lanes().update(copy).unwrap();
        assert_eq!(store.change_file("late.txt").as_deref(), Some("late"), "stopped: {stop_before_window}");
        assert_eq!(store.read(copy, "late.txt").as_deref(), Some("late"), "stopped: {stop_before_window}");
    }
}

/// An archive carries what was written into the copy's retired generations, as it carries the copy's own edits.
fn an_archive_carries_late_writes_into_retired_generations<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();

    store.lanes().archive(copy).unwrap();
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
}

/// A retired generation whose change is divergent is kept, and says why, with its capture in a backup; once a person
/// resolves the change, the next prune carries its late write and frees it.
fn a_generation_is_kept_while_its_change_is_divergent_and_freed_once_it_resolves<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let resolved = change_tree(&store);
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Divergent);
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();

    let prune = |store: &mut Store<H>| {
        let report = engine::prune(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
        report.generations.into_iter().map(|g| (g.disposition, g.backups)).collect::<Vec<_>>()
    };
    let kept = prune(&mut store);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].0, Disposition::Kept(Kept::ChangeDivergent));
    let trees = store.history.trees();
    let backed_up =
        kept[0].1.iter().any(|b| b.why == Why::ChangeDivergent && trees.file(&b.tree, "late.txt").unwrap().is_some());
    assert!(backed_up, "the capture is backed up, and says why: {:?}", kept[0].1);
    assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("late"));

    store.history.set_change(&change, resolved);
    assert_eq!(prune(&mut store)[0].0, Disposition::Freed);
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
    store.assert_no_leak(copy);
}

/// A write into a retired generation whose capture the change could not take, because it was divergent, is captured
/// again at later operations until the change takes it.
fn a_late_write_a_divergent_change_could_not_take_is_captured_again_once_it_resolves<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let resolved = change_tree(&store);
    let change = store.change.clone();

    store.history.set_change(&change, ChangeTree::Divergent);
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();
    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ChangeDivergent));
    store.lanes().update(copy).unwrap();

    store.history.set_change(&change, resolved);
    store.lanes().update(copy).unwrap();
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
}

/// A copy updated once, so its first generation is retired, with a write into that generation since.
fn retired_with_a_late_write<H: TestHistory>() -> (Store<H>, CopyId, Binding) {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();
    (store, copy, old)
}

/// A write into the live generation is listed for the operation that saves it into the change, and never again.
fn a_saved_write_into_the_live_generation_is_not_listed_again<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.write(copy, "a.txt", "mine");
    assert_eq!(store.backend.written(&place).unwrap().len(), 1);

    let report = store.lanes().update(copy).unwrap();
    assert!(!report.published, "the edit is saved into the change, and nothing is left to publish: {report:?}");
    assert_eq!(store.change_file("a.txt").as_deref(), Some("mine"));
    assert_eq!(store.backend.written(&place).unwrap(), vec![], "saved, so not listed again");
}

/// The process stops after a capture is saved and before the backend is told: the generation stays listed, and the
/// next operation reads it again and saves nothing twice.
fn a_capture_saved_but_not_acknowledged_is_read_again_and_saved_once<H: TestHistory>() {
    let (mut store, copy, _) = retired_with_a_late_write::<H>();
    let place = store.lane(copy).place;
    store.outside.during(During::Captured, Act::Stop);
    assert!(store.lanes().update(copy).is_err(), "the process stopped");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"), "the save came first");
    assert_eq!(store.backend.written(&place).unwrap().len(), 1, "still listed");

    let before = change_tree(&store);
    let backups = store.history.backups().len();
    store.lanes().update(copy).unwrap();
    assert_eq!(change_tree(&store), before, "read again, nothing saved twice");
    assert_eq!(store.history.backups().len(), backups);
    assert_eq!(store.backend.written(&place).unwrap(), vec![], "acknowledged");
}

/// A write after the epoch was sampled and before the capture is acknowledged leaves a later epoch: the generation
/// stays listed, and the operation's capture after its publish carries the write.
fn a_write_after_the_epoch_was_sampled_is_carried_and_not_lost<H: TestHistory>() {
    let (mut store, copy, old) = retired_with_a_late_write::<H>();
    let place = store.lane(copy).place;
    let act = Act::Write { generation: old, path: "later.txt".into(), bytes: Some(b"later".to_vec().into()) };
    store.outside.during(During::Captured, act);
    let report = store.lanes().update(copy).unwrap();
    assert!(report.published, "the first capture moved the change: {report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
    assert_eq!(store.change_file("later.txt").as_deref(), Some("later"), "listed again after its publish");
    assert_eq!(store.backend.written(&place).unwrap(), vec![]);
}

crate::on_both_histories!(
    a_late_write_into_a_retired_generation_reaches_the_change_at_the_next_update,
    an_archive_carries_late_writes_into_retired_generations,
    a_capture_saved_but_not_acknowledged_is_read_again_and_saved_once,
    a_write_after_the_epoch_was_sampled_is_carried_and_not_lost,
    a_saved_write_into_the_live_generation_is_not_listed_again,
);

crate::on_memory_history!(
    an_edit_made_during_divergence_reaches_the_change_once_it_is_resolved,
    each_new_edit_during_divergence_is_backed_up_once,
    a_generation_is_kept_while_its_change_is_divergent_and_freed_once_it_resolves,
    a_late_write_a_divergent_change_could_not_take_is_captured_again_once_it_resolves,
);
