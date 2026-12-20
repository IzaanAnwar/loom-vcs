//! Saves: what a hook's save reads, what it publishes, and what its journal keeps (tests 14, 21 to 24).

use std::time::Duration;

use loom_vcs_core::lanes::backend::CopyBackend as _;
use loom_vcs_core::lanes::dirty::{Dirty, Touched};
use loom_vcs_core::lanes::engine::{Op, Report, Saved, Why};
use loom_vcs_core::lanes::history::ChangeTree;
use loom_vcs_core::lanes::ids::CopyId;

use super::fixture::{Store, TestHistory};

const BUDGET: Duration = Duration::from_secs(2);

/// The paths, in the copy's live generation.
fn written<H: TestHistory>(store: &mut Store<H>, copy: CopyId, paths: &[&str]) -> Dirty {
    let generation = store.lane(copy).live.unwrap().id;
    Dirty::Paths(paths.iter().map(|path| Touched { generation, path: path.to_string() }).collect())
}

fn saved<H: TestHistory>(store: &mut Store<H>, copy: CopyId, dirty: &Dirty) -> Report {
    match store.lanes().save(copy, dirty, BUDGET).unwrap() {
        Saved::Done(report) => {
            assert!(report.saved && report.obstruction.is_none(), "{report:?}");
            report
        }
        deferred => panic!("{deferred:?}"),
    }
}

fn journal<H: TestHistory>(store: &mut Store<H>, copy: CopyId) -> Dirty {
    let place = store.lane(copy).place;
    store.backend.journal(&place).unwrap().open().unwrap().dirty
}

fn append<H: TestHistory>(store: &mut Store<H>, copy: CopyId, dirty: &Dirty) {
    let place = store.lane(copy).place;
    store.backend.journal(&place).unwrap().append(dirty).unwrap();
}

/// Test 21: a hinted save reads its paths and the paths the journal holds open, and nothing else. A file written and
/// named by no hint waits for a walk.
fn a_hinted_save_reads_only_its_paths_and_the_journals<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1"), ("b.txt", "1"), ("c.txt", "1")]);
    let copy = store.create("main");
    for path in ["a.txt", "b.txt", "c.txt"] {
        store.write(copy, path, "2");
    }
    let left_open = written(&mut store, copy, &["b.txt"]);
    append(&mut store, copy, &left_open);

    let reads = store.backend.reads();
    let hint = written(&mut store, copy, &["a.txt"]);
    saved(&mut store, copy, &hint);
    assert_eq!(store.backend.reads() - reads, 2);
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
    assert_eq!(store.change_file("b.txt").as_deref(), Some("2"));
    assert_eq!(store.change_file("c.txt").as_deref(), Some("1"), "no hint named it");
    assert!(journal(&mut store, copy).is_nothing());
}

/// Test 22: a save that finds nothing new publishes nothing, and its journal empties.
fn a_save_that_finds_nothing_new_publishes_nothing_and_empties_the_journal<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let unchanged = written(&mut store, copy, &["a.txt"]);
    append(&mut store, copy, &unchanged);
    let head = store.history.head().unwrap().op;
    saved(&mut store, copy, &Dirty::nothing());
    assert_eq!(store.history.head().unwrap().op, head, "nothing was published");
    assert!(journal(&mut store, copy).is_nothing());
}

/// Test 23: a save that cannot have the copy in its budget defers, and a save that died after its journal entry
/// leaves it too: the next save carries both.
fn deferred_and_killed_saves_leave_their_paths_for_the_next_save<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1"), ("b.txt", "1")]);
    let copy = store.create("main");
    store.write(copy, "a.txt", "2");
    store.write(copy, "b.txt", "2");
    let a = written(&mut store, copy, &["a.txt"]);
    let b = written(&mut store, copy, &["b.txt"]);

    let busy = store.lanes().start(copy, Op::Update).unwrap().pause();
    let deferred = store.lanes().save(copy, &a, BUDGET).unwrap();
    assert!(matches!(deferred, Saved::Deferred { .. }), "{deferred:?}");
    drop(busy);
    append(&mut store, copy, &b);
    assert_eq!(store.change_file("a.txt").as_deref(), Some("1"));

    saved(&mut store, copy, &Dirty::nothing());
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
    assert_eq!(store.change_file("b.txt").as_deref(), Some("2"));
    assert!(journal(&mut store, copy).is_nothing());
}

/// Test 24: after a tool that names no paths, the save walks the copy and finds every write.
fn a_save_after_a_tool_that_names_no_paths_walks_the_copy<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1"), ("b.txt", "1")]);
    let copy = store.create("main");
    store.write(copy, "a.txt", "2");
    store.write(copy, "new.txt", "made by a shell command");
    let reads = store.backend.reads();
    saved(&mut store, copy, &Dirty::Unknown);
    assert_eq!(store.backend.reads() - reads, 2, "every file written since the build");
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
    assert_eq!(store.change_file("new.txt").as_deref(), Some("made by a shell command"));
}

/// Test 14: a save into a change no save may rewrite keeps the capture in one `Immutable` backup, and the journal
/// lets go of the paths once that backup is published.
fn a_save_into_an_immutable_change_is_backed_up_and_then_the_journal_clears<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let landed = store.tree(&[("a.txt", "1")]);
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Immutable(landed));
    store.write(copy, "a.txt", "2");
    let hint = written(&mut store, copy, &["a.txt"]);
    let report = saved(&mut store, copy, &hint);
    assert_eq!(report.backups.iter().map(|backup| backup.why).collect::<Vec<_>>(), vec![Why::Immutable]);
    assert_eq!(store.history.backups().len(), 1);
    assert!(journal(&mut store, copy).is_nothing());
}

crate::on_both_histories!(
    a_hinted_save_reads_only_its_paths_and_the_journals,
    a_save_that_finds_nothing_new_publishes_nothing_and_empties_the_journal,
    deferred_and_killed_saves_leave_their_paths_for_the_next_save,
    a_save_after_a_tool_that_names_no_paths_walks_the_copy,
    a_save_into_an_immutable_change_is_backed_up_and_then_the_journal_clears,
);
