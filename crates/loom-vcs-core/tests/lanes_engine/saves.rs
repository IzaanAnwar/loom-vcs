//! Saves: what a hook's save reads, what it publishes, and what its journal keeps.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use loom_vcs_core::lanes::backend::CopyBackend as _;
use loom_vcs_core::lanes::dirty::{Dirty, Touched};
use loom_vcs_core::lanes::engine::{Op, Report, Saved, Step, Why};
use loom_vcs_core::lanes::history::ChangeTree;
use loom_vcs_core::lanes::ids::CopyId;

use super::fixture::{MemoryStore, Store, TestHistory, run_to, text};

const BUDGET: Duration = Duration::from_secs(2);

/// The paths, in the copy's live generation.
fn written<H: TestHistory>(store: &mut Store<H>, copy: CopyId, paths: &[&str]) -> Dirty {
    let generation = store.lane(copy).live.unwrap().id;
    Dirty::Paths(paths.iter().map(|path| Touched { generation, path: path.to_string() }).collect())
}

fn saved<H: TestHistory>(store: &mut Store<H>, copy: CopyId, dirty: &Dirty) -> Report {
    match store.lanes().save(copy, dirty, BUDGET).unwrap() {
        Saved::Done(report) => {
            assert!(report.in_history && report.obstruction.is_none(), "{report:?}");
            report
        }
        deferred => panic!("{deferred:?}"),
    }
}

fn journal<H: TestHistory>(store: &mut Store<H>, copy: CopyId) -> Dirty {
    let place = store.lane(copy).place;
    store.backend.journal(&place, None).unwrap().open().unwrap().dirty
}

fn append<H: TestHistory>(store: &mut Store<H>, copy: CopyId, dirty: &Dirty) {
    let place = store.lane(copy).place;
    store.backend.journal(&place, None).unwrap().append(dirty).unwrap();
}

/// A hinted save reads its paths and the paths the journal holds open, and nothing else. A file written and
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

/// A save that finds nothing new publishes nothing, and its journal empties.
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

/// A save that cannot have the copy in its budget defers, and a save that died after its journal entry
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

/// After a tool that names no paths, the save walks the copy and finds every write.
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

/// A save into a change no save may rewrite keeps the capture in one `Immutable` backup, and the journal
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

/// While the change has several visible commits, a hinted save keeps what it read open in the journal, since its
/// capture is kept whole and the next capture starts from the same base: the next save's backup holds every edit
/// since the last carry, and once a person picks a commit, a save with no hint carries them all.
fn hinted_saves_during_divergence_keep_their_paths_until_the_change_takes_them<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1"), ("b.txt", "1")]);
    let copy = store.create("main");
    let head = store.history.head().unwrap();
    let original = store.history.change_tree(&head, &store.change).unwrap();
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Divergent);
    store.write(copy, "a.txt", "2");
    let a = written(&mut store, copy, &["a.txt"]);
    store.lanes().save(copy, &a, BUDGET).unwrap();
    store.write(copy, "b.txt", "2");
    let b = written(&mut store, copy, &["b.txt"]);
    let Saved::Done(second) = store.lanes().save(copy, &b, BUDGET).unwrap() else { panic!("the save deferred") };
    let backup = second.backups.iter().rfind(|backup| backup.why == Why::ChangeDivergent).expect("a backup");
    let in_backup = store.history.trees().file(&backup.tree, "a.txt").unwrap().map(|file| text(file.bytes));
    assert_eq!(in_backup.as_deref(), Some("2"), "the second backup holds the first save's edit");

    store.history.set_change(&change, original);
    store.lanes().save(copy, &Dirty::nothing(), BUDGET).unwrap();
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
    assert_eq!(store.change_file("b.txt").as_deref(), Some("2"));
}

/// A save that meets a publish an earlier run left pending builds and swaps no generation: a publish that still
/// needs its act is left for the next update, and one that only needs recording is recorded, with what was
/// written into the generation it retired carried into the change. Either way the save defers, and the copy
/// stays where the next update finds it.
fn a_save_that_meets_a_pending_publish_builds_nothing_and_defers<H: TestHistory>() {
    for stop_at in [Step::Act, Step::Check] {
        let mut store = Store::<H>::with(&[("a.txt", "1")]);
        let copy = store.create("main");
        let old = store.lane(copy).live.unwrap();
        store.move_change(&[("a.txt", "2")]);
        let built = {
            let mut lanes = store.lanes();
            let mut run = lanes.start(copy, Op::Update).unwrap();
            run_to(&mut run, stop_at);
            drop(run);
            lanes.lane(copy).unwrap().pending.unwrap().next.unwrap()
        };
        store.outside.write(&old.binding, "late.txt", Some(b"late")).unwrap();

        let outcome = store.lanes().save(copy, &Dirty::nothing(), BUDGET).unwrap();
        let lane = store.lane(copy);
        let live = lane.live.unwrap().id;
        let after = if stop_at == Step::Act { old.id } else { built.id };
        assert_eq!(live, after, "stopped before {stop_at:?}: the save built no generation of its own");
        assert_eq!(lane.pending.is_some(), stop_at == Step::Act, "stopped before {stop_at:?}");
        let Saved::Deferred { why, recovered } = &outcome else { panic!("stopped before {stop_at:?}: {outcome:?}") };
        assert_eq!(*recovered, None, "stopped before {stop_at:?}");
        assert_eq!(why.contains("run update"), stop_at == Step::Act, "stopped before {stop_at:?}: {why}");
        // Before the act the old generation is still at the name, with the write; after it the built one is.
        let at_name = store.read(copy, "late.txt");
        assert_eq!(at_name.is_some(), stop_at == Step::Act, "stopped before {stop_at:?}");

        let report = store.lanes().update(copy).unwrap();
        assert_eq!(report.obstruction, None, "stopped before {stop_at:?}");
        assert_eq!(store.change_file("late.txt").as_deref(), Some("late"), "stopped before {stop_at:?}");
        assert_eq!(store.read(copy, "late.txt").as_deref(), Some("late"), "stopped before {stop_at:?}");
    }
}

/// What a journal locks: its directory, or on Windows `journal.lock` in it.
fn journal_lock(dir: &Path) -> std::fs::File {
    if cfg!(windows) {
        std::fs::File::options().create(true).truncate(false).write(true).open(dir.join("journal.lock")).unwrap()
    } else {
        std::fs::File::open(dir).unwrap()
    }
}

/// A save waits for its journal's lock within its budget, then defers. What its caller said was written is not
/// lost: the next save walks the copy.
#[test]
fn a_held_journal_lock_defers_a_save_within_its_budget() {
    let journals = tempfile::tempdir().unwrap();
    let mut store = MemoryStore::with(&[("a.txt", "1"), ("b.txt", "1")]);
    store.backend.journals_in(journals.path());
    let copy = store.create("main");
    saved(&mut store, copy, &Dirty::nothing());
    let dir = std::fs::read_dir(journals.path()).unwrap().next().unwrap().unwrap().path();
    store.write(copy, "a.txt", "2");
    store.write(copy, "b.txt", "2");
    let hint = written(&mut store, copy, &["a.txt"]);

    let lock = journal_lock(&dir);
    lock.lock().unwrap();
    let holder = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(3));
        drop(lock);
    });
    let started = Instant::now();
    let outcome = store.lanes().save(copy, &hint, Duration::from_millis(200)).unwrap();
    let waited = started.elapsed();
    holder.join().unwrap();
    assert!(matches!(outcome, Saved::Deferred { .. }), "{outcome:?}");
    assert!(waited < Duration::from_secs(2), "a save with a budget of 200 ms waited {waited:?}");

    let reads = store.backend.reads();
    saved(&mut store, copy, &Dirty::nothing());
    assert_eq!(store.backend.reads() - reads, 2, "the next save walked the copy");
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
    assert_eq!(store.change_file("b.txt").as_deref(), Some("2"));
}

/// Keeps each copy's save journal in a file under a scratch directory, so a test can lose it.
fn with_journal_files<H: TestHistory>(store: &mut Store<H>) -> tempfile::TempDir {
    let files = tempfile::tempdir().unwrap();
    store.backend.journals_in(files.path());
    files
}

/// The journal directory of the one copy made under `files`.
fn journal_dir(files: &Path) -> PathBuf {
    std::fs::read_dir(files).unwrap().next().unwrap().unwrap().path()
}

/// How a copy loses its save journal: its private area, the journal file alone, or a power cut soon after the copy
/// was made, which leaves the file empty.
#[derive(Clone, Copy, Debug)]
enum Loss {
    Area,
    File,
    Emptied,
}

impl Loss {
    fn apply(self, dir: &Path) {
        match self {
            Self::Area => std::fs::remove_dir_all(dir).unwrap(),
            Self::File => std::fs::remove_file(dir.join("journal")).unwrap(),
            Self::Emptied => std::fs::write(dir.join("journal"), "").unwrap(),
        }
    }
}

/// A lost journal means anything may have changed: the first save after the loss walks the copy and finds every
/// write, whatever its hint names. Only that one walks: the save after it reads its hint alone.
fn a_save_after_its_journal_is_lost_walks_the_copy<H: TestHistory>() {
    for loss in [Loss::Area, Loss::File, Loss::Emptied] {
        let mut store = Store::<H>::with(&[("a.txt", "1"), ("b.txt", "1")]);
        let files = with_journal_files(&mut store);
        let copy = store.create("main");
        saved(&mut store, copy, &Dirty::nothing());
        store.write(copy, "a.txt", "2");
        store.write(copy, "b.txt", "2");
        loss.apply(&journal_dir(files.path()));

        let reads = store.backend.reads();
        let hint = written(&mut store, copy, &["a.txt"]);
        saved(&mut store, copy, &hint);
        assert_eq!(store.backend.reads() - reads, 2, "{loss:?}: the save walked the copy");
        assert_eq!(store.change_file("a.txt").as_deref(), Some("2"), "{loss:?}");
        assert_eq!(store.change_file("b.txt").as_deref(), Some("2"), "{loss:?}");

        store.write(copy, "a.txt", "3");
        let reads = store.backend.reads();
        let hint = written(&mut store, copy, &["a.txt"]);
        saved(&mut store, copy, &hint);
        assert_eq!(store.backend.reads() - reads, 1, "{loss:?}: the save after the walk read its hint alone");
        assert_eq!(store.change_file("a.txt").as_deref(), Some("3"), "{loss:?}");
    }
}

/// A save that can neither read nor reset its journal, here for a link in its directory's place, walks the copy and
/// says why in its report.
#[cfg(unix)]
#[test]
fn a_save_that_cannot_read_its_journal_walks_the_copy_and_says_why() {
    let mut store = MemoryStore::with(&[("a.txt", "1"), ("b.txt", "1")]);
    let files = with_journal_files(&mut store);
    let copy = store.create("main");
    saved(&mut store, copy, &Dirty::nothing());
    let dir = journal_dir(files.path());
    let elsewhere = files.path().join("elsewhere");
    std::fs::rename(&dir, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
    store.write(copy, "a.txt", "2");
    store.write(copy, "b.txt", "2");

    let reads = store.backend.reads();
    let report = saved(&mut store, copy, &Dirty::nothing());
    assert!(report.journal_unreadable.is_some(), "{report:?}");
    assert_eq!(store.backend.reads() - reads, 2, "the save walked the copy and read both writes");
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
    assert_eq!(store.change_file("b.txt").as_deref(), Some("2"));
}

/// A hook's append comes before the copy's lock, so a save that cannot have the copy keeps what its caller named for
/// the next save: with the journal in a file, and with the copy's private area lost while the lock is held.
fn a_save_behind_a_held_copy_lock_leaves_its_hint_for_the_next_save<H: TestHistory>() {
    for area_lost in [false, true] {
        let mut store = Store::<H>::with(&[("a.txt", "1")]);
        let files = with_journal_files(&mut store);
        let copy = store.create("main");
        saved(&mut store, copy, &Dirty::nothing());
        store.write(copy, "a.txt", "2");
        let busy = store.lanes().start(copy, Op::Update).unwrap().pause();
        if area_lost {
            Loss::Area.apply(&journal_dir(files.path()));
        }
        let a = written(&mut store, copy, &["a.txt"]);
        let deferred = store.lanes().save(copy, &a, BUDGET).unwrap();
        assert!(matches!(deferred, Saved::Deferred { .. }), "area lost: {area_lost}: {deferred:?}");
        drop(busy);

        saved(&mut store, copy, &Dirty::nothing());
        assert_eq!(store.change_file("a.txt").as_deref(), Some("2"), "area lost: {area_lost}");
    }
}

crate::on_both_histories!(
    a_save_after_its_journal_is_lost_walks_the_copy,
    a_save_behind_a_held_copy_lock_leaves_its_hint_for_the_next_save,
    a_hinted_save_reads_only_its_paths_and_the_journals,
    a_save_that_finds_nothing_new_publishes_nothing_and_empties_the_journal,
    deferred_and_killed_saves_leave_their_paths_for_the_next_save,
    a_save_after_a_tool_that_names_no_paths_walks_the_copy,
    a_save_into_an_immutable_change_is_backed_up_and_then_the_journal_clears,
    a_save_that_meets_a_pending_publish_builds_nothing_and_defers,
);

crate::on_memory_history!(hinted_saves_during_divergence_keep_their_paths_until_the_change_takes_them);
