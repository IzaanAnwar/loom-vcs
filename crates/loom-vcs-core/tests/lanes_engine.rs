//! The lane engine over the memory backend and history: what a person and a writer in the copy see through create,
//! update and archive, interrupted runs, foreign entries, prunes, and a store at scale.

#[path = "lanes_engine/abandon.rs"]
mod abandon;
#[path = "lanes_engine/captures.rs"]
mod captures;
#[path = "lanes_engine/contention.rs"]
mod contention;
#[path = "lanes_engine/fixture.rs"]
mod fixture;
#[path = "lanes_engine/prune.rs"]
mod prune;
#[path = "lanes_engine/recovery.rs"]
mod recovery;
#[path = "lanes_engine/saves.rs"]
mod saves;
#[path = "lanes_engine/scale.rs"]
mod scale;

use loom_vcs_core::Error;
use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::engine::{Behind, Chain, Op, Step, Why};
use loom_vcs_core::lanes::history::ChangeTree;
use loom_vcs_core::lanes::lane::LaneState;

use self::fixture::{Store, TestHistory, run_to, text};

fn a_new_copy_shows_its_change_and_an_update_publishes_where_the_change_moved<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"));

    store.move_change(&[("a.txt", "2")]);
    let report = store.lanes().update(copy).unwrap();
    assert!(report.published && report.obstruction.is_none(), "{report:?}");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    assert_eq!(store.retired(copy).len(), 1, "the replaced generation retires");
    store.assert_no_leak(copy);
}

fn edits_in_the_copy_reach_the_change_before_the_copy_moves_on<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.write(copy, "b.txt", "mine");
    store.move_change(&[("a.txt", "2")]);

    store.lanes().update(copy).unwrap();
    assert_eq!(store.change_file("b.txt").as_deref(), Some("mine"));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    assert_eq!(store.read(copy, "b.txt").as_deref(), Some("mine"));
}

fn an_update_with_nothing_new_publishes_nothing<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let live = store.lane(copy).live;

    let report = store.lanes().update(copy).unwrap();
    assert!(!report.published, "{report:?}");
    assert_eq!(store.lane(copy).live, live);
}

fn untracked_and_ignored_files_move_to_the_new_generation<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    store.backend.ignore("target/");
    let copy = store.create("main");
    store.write(copy, "target/out", "built");
    store.move_change(&[("a.txt", "2")]);

    store.lanes().update(copy).unwrap();
    assert_eq!(store.read(copy, "target/out").as_deref(), Some("built"));
    assert_eq!(store.change_file("target/out"), None, "ignored files never enter the change");
}

fn a_write_through_the_old_generation_during_the_publish_is_carried_and_published<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::WindowCapture);
    outside.write(&old, "late.txt", Some(b"written while the copy moved")).unwrap();
    let report = run.finish().unwrap();

    assert_eq!((report.chain, report.behind.clone()), (Chain::Published, Some(Behind::Current)), "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("written while the copy moved"));
    assert_eq!(store.read(copy, "late.txt").as_deref(), Some("written while the copy moved"));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
}

/// Late writes land again during the update that publishes the first ones: one chain per operation, so the second
/// batch is in the change and the report says the copy is behind it.
fn late_writes_during_the_chained_update_are_carried_and_reported_as_behind<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let first = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::WindowCapture);
    outside.write(&first, "late.txt", Some(b"one")).unwrap();
    run.step().unwrap();
    run_to(&mut run, Step::WindowCapture);
    outside.write(&first, "later.txt", Some(b"two")).unwrap();
    let report = run.finish().unwrap();

    assert_eq!(report.chain, Chain::LimitReached, "{report:?}");
    assert!(matches!(report.behind, Some(Behind::Behind { .. })), "{report:?}");
    assert_eq!(store.change_file("later.txt").as_deref(), Some("two"), "carried into the change");
    assert_eq!(store.read(copy, "later.txt"), None, "not published yet");
    assert_eq!(store.lanes().update(copy).unwrap().behind, Some(Behind::Current));
    assert_eq!(store.read(copy, "later.txt").as_deref(), Some("two"));
}

/// The update that would publish late writes stops: the report says so, and the writes are in the change.
fn a_chained_update_that_stops_is_reported<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    let first = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::WindowCapture);
    outside.write(&first, "late.txt", Some(b"late")).unwrap();
    run.step().unwrap();
    outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    let report = run.finish().unwrap();

    assert_eq!(report.chain, Chain::Stopped(Obstruction::ForeignAtName), "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
}

/// A stopped copy says where it stands: an update helps when the change moved, and none helps when it is gone.
fn a_stopped_copy_reports_how_far_behind_its_change_it_is<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    store.move_change(&[("a.txt", "2")]);
    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName));
    assert!(matches!(report.behind, Some(Behind::Behind { .. })), "{report:?}");

    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Gone);
    store.write(copy, "mine.txt", "edit");
    let report = store.lanes().update(copy).unwrap();
    assert_eq!((report.obstruction, report.behind.clone()), (Some(Obstruction::ChangeGone), Some(Behind::ChangeGone)));
    let [backup] = &report.backups[..] else { panic!("the copy's edit is backed up: {report:?}") };
    assert_eq!(backup.why, Why::ChangeGone);
    assert_eq!(
        store.history.trees().file(&backup.tree, "mine.txt").unwrap().map(|f| text(f.bytes)).as_deref(),
        Some("edit")
    );
    assert_eq!(store.lanes().archive(copy).unwrap().behind, None, "an archived copy stands nowhere");
}

fn archiving_frees_the_name_for_a_new_copy_and_names_are_unique_by_their_folded_form<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("Main");
    let change = store.change.clone();
    let taken = store.lanes().create("MAIN", &change).unwrap_err();
    assert!(matches!(taken, Error::Refused(_)), "{taken:?}");

    store.write(copy, "notes.txt", "kept");
    store.lanes().archive(copy).unwrap();
    assert_eq!(store.lane(copy).state, LaneState::Archived);
    assert_eq!(store.read(copy, "a.txt"), None, "the copy left its name");
    assert_eq!(store.change_file("notes.txt").as_deref(), Some("kept"), "an archive carries the copy's edits");

    let again = store.create("main");
    assert_ne!(again, copy);
    assert_eq!(store.read(again, "notes.txt").as_deref(), Some("kept"));
}

fn a_divergent_change_stops_the_copy_and_its_edits_are_kept_whole<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.write(copy, "mine.txt", "edit");
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Divergent);

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ChangeDivergent));
    assert_eq!(store.read(copy, "mine.txt").as_deref(), Some("edit"), "the copy is left as it is");
    let trees = store.history.trees();
    let kept = store.history.backups().iter().any(|t| trees.file(t, "mine.txt").unwrap().is_some());
    assert!(kept, "no commit could take the edits, so a backup holds them");
}

fn a_copy_whose_change_was_abandoned_can_still_be_archived<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Gone);

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ChangeGone));
    let report = store.lanes().archive(copy).unwrap();
    assert_eq!(report.obstruction, None);
    assert_eq!(store.lane(copy).state, LaneState::Archived);
}

/// A change on trunk is no longer ours to rewrite: the copy stops, its edits are kept whole in a backup, and the change
/// keeps its commit.
fn a_save_into_a_change_that_landed_is_kept_whole_in_a_backup<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let head = store.history.head().unwrap();
    let ChangeTree::One(landed) = store.history.change_tree(&head, &store.change).unwrap() else { panic!("no tree") };
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Immutable(landed.clone()));
    store.write(copy, "mine.txt", "edit");

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ChangeImmutable));
    let head = store.history.head().unwrap();
    assert_eq!(store.history.change_tree(&head, &change).unwrap(), ChangeTree::Immutable(landed));
    let trees = store.history.trees();
    let kept = |tree| trees.file(tree, "mine.txt").unwrap().is_some();
    assert!(report.backups.iter().any(|b| b.why == Why::Immutable && kept(&b.tree)), "{report:?}");
    assert!(store.history.backups().iter().any(kept), "the history keeps the backup");
    assert_eq!(store.read(copy, "mine.txt").as_deref(), Some("edit"), "the copy is left as it is");
}

fn a_save_takes_the_publisher_lock_after_three_lost_compares_so_busy_writers_cannot_starve_it<H: TestHistory>() {
    for (others, longest) in [(2, 2), (50, 3)] {
        let mut store = Store::<H>::with(&[("a.txt", "1")]);
        let copy = store.create("main");
        store.move_change(&[("a.txt", "2")]);
        store.history.interfere(others);
        let report = store.lanes().update(copy).unwrap();
        assert!(report.published, "{others} other writers: {report:?}");
        assert_eq!(store.history.longest_losing(), longest, "{others} other writers");
        assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    }
}

crate::on_both_histories!(
    a_new_copy_shows_its_change_and_an_update_publishes_where_the_change_moved,
    edits_in_the_copy_reach_the_change_before_the_copy_moves_on,
    an_update_with_nothing_new_publishes_nothing,
    untracked_and_ignored_files_move_to_the_new_generation,
    a_write_through_the_old_generation_during_the_publish_is_carried_and_published,
    late_writes_during_the_chained_update_are_carried_and_reported_as_behind,
    a_chained_update_that_stops_is_reported,
    a_stopped_copy_reports_how_far_behind_its_change_it_is,
    archiving_frees_the_name_for_a_new_copy_and_names_are_unique_by_their_folded_form,
    a_copy_whose_change_was_abandoned_can_still_be_archived,
    a_save_into_a_change_that_landed_is_kept_whole_in_a_backup,
    a_save_takes_the_publisher_lock_after_three_lost_compares_so_busy_writers_cannot_starve_it,
);

crate::on_memory_history!(a_divergent_change_stops_the_copy_and_its_edits_are_kept_whole);
