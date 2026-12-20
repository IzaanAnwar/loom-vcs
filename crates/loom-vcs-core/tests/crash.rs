//! Crash safety: a real child process is killed at each kill point while it saves, updates, rebases, imports or folds,
//! then the store is reopened. Nothing that was saved or typed is lost, the operation log stays readable, the head
//! names one operation and records whose every node reads, and the store passes a full consistency check.
//!
//! Each kill point also runs as a power cut: after the kill, every write the store's own flush journal does not show
//! as durable is undone, in each of the ways a file system may leave it (`common::power`).

#![cfg(feature = "test-fault")]

mod common;

use std::path::Path;
use std::process::Command;

use common::other::Other;
use common::power::{UNFLUSHED, Unflushed, power_cut, tree_under};
use common::{Env, file, prov};
use loom_vcs_core::engine::{BackendKind, ChangeInfo, FsckDepth, JjHistory, Repo, Rev, UndoTarget};
use loom_vcs_core::fault::KILLED_AT;
use loom_vcs_core::lanes::history::{Edit, History as _, Published};
use loom_vcs_fixtures::write;

/// Kill points on the snapshot path, in the order a snapshot passes them.
const SNAPSHOT_POINTS: &[&str] = &[
    "wc.snapshot.after",
    "tx.write.before",
    "tx.publish.before",
    "flush.contents.after",
    "flush.moved",
    "flush.moved#2",
    "flush.objects.after",
    "head.rename.before",
    "head.renamed",
    "head.barrier.before",
    "tx.publish.after",
    "wc.finish.before",
];

/// Kill points while a moved change's files are written into the working copy.
const CHECKOUT_POINTS: &[&str] =
    &["wc.check_out.before", "wc.check_out.after", "wc.place.before", "wc.placed", "wc.finish.before", "wc.updated"];

/// Kill points of a transaction that touches no working copy (a rebase).
const TRANSACTION_POINTS: &[&str] = &[
    "tx.write.before",
    "tx.publish.before",
    "flush.contents.after",
    "flush.moved",
    "flush.moved#2",
    "flush.objects.after",
    "head.rename.before",
    "head.renamed",
    "head.barrier.before",
    "tx.publish.after",
];

const FOLD_POINTS: &[&str] = &["fold.objects.after", "fold.chain.after", "fold.done"];

/// Kill points of a records-only write, in the order it passes them.
const RECORDS_POINTS: &[&str] =
    &["nodes.ordered", "nodes.renamed", "head.rename.before", "head.renamed", "head.barrier.before"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// The process dies; what it wrote stays on disk.
    Kill,
    /// The machine loses power; only what the store made durable is sure to stay.
    Power(Unflushed),
}

const CUTS: &[Cut] = &[
    Cut::Kill,
    Cut::Power(Unflushed::Gone),
    Cut::Power(Unflushed::Empty),
    Cut::Power(Unflushed::Half),
    Cut::Power(Unflushed::Reordered),
];

/// Runs `case` for each of `cases` and fails once, naming every one that failed.
fn each<T: std::fmt::Debug>(cases: impl IntoIterator<Item = T>, case: impl Fn(&T)) {
    let mut failed = vec![];
    for one in cases {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(&one))).is_err() {
            failed.push(format!("{one:?}"));
        }
    }
    assert!(failed.is_empty(), "failed cases: {failed:#?}");
}

/// Every pair of a kill point and a way the power cut may leave what was not flushed.
fn cuts_at<'a>(points: &'a [&'a str]) -> impl Iterator<Item = (&'a str, Unflushed)> {
    points.iter().flat_map(|point| UNFLUSHED.iter().map(move |left| (*point, *left)))
}

fn kind_arg(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Git => "git",
    }
}

/// Whether a child died at `point`: it printed the kill point's marker, then aborted the way this platform reports
/// an abort. A child that failed any other way was not killed there.
fn killed_at(out: &std::process::Output, point: &str) -> bool {
    #[cfg(unix)]
    let aborted = {
        use std::os::unix::process::ExitStatusExt as _;
        // SIGABRT, the same number on every Unix this runs on.
        out.status.signal() == Some(6)
    };
    #[cfg(windows)]
    // `std::process::abort` fails fast there: STATUS_STACK_BUFFER_OVERRUN, not the C runtime's exit code 3.
    let aborted = out.status.code() == Some(0xC000_0409_u32 as i32);
    let marker = format!("{KILLED_AT}{point}\n");
    aborted && String::from_utf8_lossy(&out.stderr).contains(&marker)
}

/// Runs the child and asserts it died at the kill point (a child that finishes means the point was never reached),
/// recording what it flushed in `journal`.
fn run_killed(kind: BackendKind, store: &Path, wc: &Path, point: &str, action: &[&str], journal: &Path) {
    let name = wc.file_name().unwrap().to_str().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
        .args([kind_arg(kind), &store.display().to_string(), name, &wc.display().to_string()])
        .args(action)
        .env("LOOM_VCS_KILL_AT", point)
        .env("LOOM_VCS_FLUSH_LOG", journal)
        .output()
        .expect("running the crash child");
    assert!(
        killed_at(&out, point),
        "child was not killed at {point}: {:?} {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The child run to its end.
fn run_child(store: &Path, wc: &Path, action: &[&str]) {
    let name = wc.file_name().unwrap().to_str().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
        .args([kind_arg(BackendKind::Git), &store.display().to_string(), name, &wc.display().to_string()])
        .args(action)
        .output()
        .expect("running the child");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

/// The child killed at `point`; for a power cut, then everything under `cut_root` it had not made durable undone.
fn crash_child_in(cut_root: &Path, kind: BackendKind, store: &Path, wc: &Path, point: &str, cut: Cut, action: &[&str]) {
    let before = tree_under(cut_root);
    let journal = cut_root.with_extension("flush-journal");
    let _ = std::fs::remove_file(&journal);
    run_killed(kind, store, wc, point, action, &journal);
    if let Cut::Power(left) = cut {
        power_cut(cut_root, &before, &journal, left);
    }
}

fn crash_child(kind: BackendKind, store: &Path, wc: &Path, point: &str, cut: Cut, action: &[&str]) {
    crash_child_in(store, kind, store, wc, point, cut, action);
}

/// Children that run one after another on the same store, each killed at its point, then a power cut that undoes
/// whatever none of them made durable. A process finds what earlier ones left only in memory on disk like anything
/// else, so this is how trusting a file merely because it exists shows up.
fn crash_children(env: &Env, wc: &Path, left: Unflushed, runs: &[(&str, &[&str])]) {
    let root = env.store.root();
    let before = tree_under(root);
    let journal = root.with_extension("flush-journal");
    let _ = std::fs::remove_file(&journal);
    for (point, action) in runs {
        run_killed(BackendKind::Git, root, wc, point, action, &journal);
    }
    power_cut(root, &before, &journal, left);
}

fn assert_consistent(store: &Repo, what: &str) {
    let report = store.fsck(FsckDepth::Full).unwrap();
    assert!(report.problems.is_empty(), "{what}: {:?}", report.problems);
}

fn snapshot_crash(kind: BackendKind, point: &str, cut: Cut) {
    let env = Env::new(kind);
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &prov("a")).unwrap();
    write(&wc, "a.txt", "0\n");
    env.store.snapshot("w", &wc, &prov("a")).unwrap();

    crash_child(kind, env.store.root(), &wc, point, cut, &["write-snapshot", "a.txt", "1\n"]);

    let what = format!("{point} {cut:?}");
    let store = env.reopen();
    let heads = store.op_heads().unwrap_or_else(|e| panic!("{what}: {e:?}"));
    assert_eq!(heads.len(), 1, "{what}: the one HEAD names");
    store.oplog(1000).unwrap();
    store.snapshot("w", &wc, &prov("a")).unwrap();
    assert_eq!(file(&wc, "a.txt").unwrap(), "1\n", "{what}: file on disk");
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"1\n", "{what}: saved");
    assert_eq!(store.snapshot("w", &wc, &prov("a")).unwrap().op_id, None, "{what}: settled");
    for head in store.visible_heads().unwrap() {
        assert!(!store.provenance(&Rev::Commit(&head)).unwrap().is_empty(), "{what}: who wrote {head}");
    }
    assert_consistent(&store, &what);
}

fn checkout_crash(kind: BackendKind, point: &str, cut: Cut) {
    let env = Env::new(kind);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let base = env
        .store
        .write_change(&Rev::Commit(&root), &[("t.txt", Some(b"t0\n")), ("gone.txt", Some(b"g\n"))], "trunk", &p)
        .unwrap();
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&base.commit_id)), &p).unwrap();
    write(&wc, "mine.txt", "saved\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let trunk = env
        .store
        .write_change(&Rev::Commit(&base.commit_id), &[("t.txt", Some(b"t1\n")), ("gone.txt", None)], "moves", &p)
        .unwrap();
    env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&trunk.commit_id), &p).unwrap();
    write(&wc, "unsaved.txt", "typed\n");

    // The cut takes in the copy and the update's stage beside it as well as the store.
    crash_child_in(env.dir.path(), kind, env.store.root(), &wc, point, cut, &["update"]);

    let what = format!("{point} {cut:?}");
    let store = env.reopen();
    store.update("w", &wc, &p).unwrap();
    for (path, want) in [("t.txt", "t1\n"), ("mine.txt", "saved\n"), ("unsaved.txt", "typed\n")] {
        assert_eq!(file(&wc, path).as_deref(), Some(want), "{what}: {path} on disk");
        assert_eq!(
            store.read_file(&Rev::WorkingCopy("w"), path).unwrap().as_deref(),
            Some(want.as_bytes()),
            "{what}: {path} saved"
        );
    }
    assert_eq!(file(&wc, "gone.txt"), None, "{what}: gone.txt on disk");
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "gone.txt").unwrap(), None, "{what}: gone.txt saved");
    assert_eq!(store.op_heads().unwrap().len(), 1, "{what}");
    assert_consistent(&store, &what);
}

fn rebase_crash(point: &str, cut: Cut) {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let base = env.store.write_change(&Rev::Commit(&root), &[("f.txt", Some(b"base\n"))], "base", &p).unwrap();
    let mine = env.store.write_change(&Rev::Commit(&base.commit_id), &[("m.txt", Some(b"m\n"))], "mine", &p).unwrap();
    let onto = env.store.write_change(&Rev::Commit(&base.commit_id), &[("o.txt", Some(b"o\n"))], "onto", &p).unwrap();
    let wc = env.wc_path("w");

    crash_child(BackendKind::Git, env.store.root(), &wc, point, cut, &["rebase", &mine.change_id, &onto.commit_id]);

    let what = format!("{point} {cut:?}");
    let store = env.reopen();
    assert_consistent(&store, &what);
    // The rebase happened or it did not; either way it can be run (again) and its change keeps its content.
    store.rebase(&Rev::Change(&mine.change_id), &Rev::Commit(&onto.commit_id), &p).unwrap();
    let now = store.show(&Rev::Change(&mine.change_id)).unwrap();
    assert_eq!(now.parent_commit_ids, vec![onto.commit_id.clone()], "{what}");
    assert_eq!(store.read_file(&Rev::Change(&mine.change_id), "m.txt").unwrap().unwrap(), b"m\n", "{what}");
    assert_consistent(&store, &what);
}

/// A carry cut anywhere leaves the change and the change above it one visible commit each, the one above on the
/// change's, with the saved file or without it; the save then runs again to the same end.
fn carry_crash(point: &str, cut: Cut) {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let change = env.store.write_change(&Rev::Commit(&root), &[("f.txt", Some(b"f\n"))], "change", &p).unwrap();
    let above = env.store.write_change(&Rev::Commit(&change.commit_id), &[("a.txt", Some(b"a\n"))], "above", &p);
    let above = above.unwrap();
    let wc = env.wc_path("w");
    let carry = ["carry", change.change_id.as_str(), "saved.txt", "s\n"];

    crash_child(BackendKind::Git, env.store.root(), &wc, point, cut, &carry);

    let what = format!("{point} {cut:?}");
    let store = env.reopen();
    assert_consistent(&store, &what);
    let stacked = |store: &Repo| {
        let [now] = &store.change_commits(&change.change_id).unwrap()[..] else { panic!("{what}: one commit") };
        let [top] = &store.change_commits(&above.change_id).unwrap()[..] else { panic!("{what}: one above") };
        assert_eq!(store.show(&Rev::Commit(top)).unwrap().parent_commit_ids, vec![now.clone()], "{what}");
    };
    stacked(&store);
    run_child(store.root(), &wc, &carry);
    stacked(&store);
    assert_eq!(store.read_file(&Rev::Change(&change.change_id), "saved.txt").unwrap().unwrap(), b"s\n", "{what}");
    assert_eq!(store.read_file(&Rev::Change(&above.change_id), "saved.txt").unwrap().unwrap(), b"s\n", "{what}");
    assert_consistent(&store, &what);
}

fn import_crash(point: &str, cut: Cut) {
    let env = Env::new(BackendKind::Git);
    let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
    source.commit(&[("a.txt", "a\n")], "first");
    let tip = source.commit(&[("b.txt", "b\n")], "second");
    let wc = env.wc_path("w");
    let src = source.path.display().to_string();

    crash_child(BackendKind::Git, env.store.root(), &wc, point, cut, &["import", &src, "refs/heads/main", "t"]);

    let what = format!("{point} {cut:?}");
    let store = env.reopen();
    assert_consistent(&store, &what);
    if let Ok(published) = store.show(&Rev::Bookmark("t")) {
        assert_eq!(published.commit_id, tip, "{what}");
        assert_eq!(store.read_file(&Rev::Bookmark("t"), "a.txt").unwrap().unwrap(), b"a\n", "{what}");
    }
    let imported = store.import_git_ref(&source.path, "refs/heads/main", "t", &prov("import")).unwrap();
    assert_eq!(imported.commit_id, tip, "{what}");
    assert_consistent(&store, &what);
}

fn fold_crash(point: &str, cut: Cut) {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let mut tip = env.store.root_commit_id();
    let mut written = vec![];
    for i in 0..5 {
        let c = env.store.write_change(&Rev::Commit(&tip), &[("f", Some(format!("{i}").as_bytes()))], "c", &p).unwrap();
        tip = c.commit_id.clone();
        written.push(c.commit_id);
    }
    let wc = env.wc_path("w");

    crash_child(BackendKind::Git, env.store.root(), &wc, point, cut, &["fold"]);

    let what = format!("{point} {cut:?}");
    let store = env.reopen();
    assert_consistent(&store, &what);
    let report = store.fold_keep_refs().unwrap();
    if point != "fold.done" {
        assert!(report.folded >= 1, "{what}: the interrupted fold is finished by the next one");
    }
    assert_eq!(store.keep_ref_count().unwrap(), 0, "{what}");
    assert_consistent(&store, &what);
    for id in &written {
        store.show(&Rev::Commit(id)).unwrap();
    }
}

/// The store's version, and the number the records hand out next.
fn records_state(store: Repo) -> (u64, u64) {
    let history = JjHistory::new(store, Default::default());
    let head = history.head().unwrap();
    let version = u64::from_be_bytes(head.op.as_bytes()[..8].try_into().unwrap());
    let mut lanes = head.lanes;
    (version, lanes.allocate())
}

/// Records-only writes in this process, each handing out one more number.
fn write_records(store: Repo, writes: u32) {
    let mut history = JjHistory::new(store, Default::default());
    for _ in 0..writes {
        loop {
            let head = history.head().unwrap();
            let mut lanes = head.lanes;
            lanes.allocate();
            let edit = Edit { lanes, carries: vec![], backups: vec![] };
            if let Published::Done(_) = history.publish(&head, edit).unwrap() {
                break;
            }
        }
    }
}

/// A records-only write cut at `point`: the head is the one before or the one after, every node it names reads, and
/// the same write done again, which finds the nodes the cut one left under their names, lands.
fn records_crash(point: &str, cut: Cut) {
    let env = Env::new(BackendKind::Git);
    write_records(env.reopen(), 2);
    let before = records_state(env.reopen());
    let wc = env.wc_path("w");

    crash_child(BackendKind::Git, env.store.root(), &wc, point, cut, &["records", "1"]);

    let what = format!("{point} {cut:?}");
    let after = records_state(env.reopen());
    assert!(after == before || after == (before.0 + 1, before.1 + 1), "{what}: {before:?} then {after:?}");
    assert_consistent(&env.reopen(), &what);
    write_records(env.reopen(), 1);
    assert_eq!(records_state(env.reopen()), (after.0 + 1, after.1 + 1), "{what}: the write again");
    assert_consistent(&env.reopen(), &what);
}

/// A sweep cut between its steps: every node the head names reads, and the next sweep finishes the work.
fn sweep_crash(cut: Cut) {
    let env = Env::new(BackendKind::Git);
    write_records(env.reopen(), 600);
    let before = records_state(env.reopen());
    let wc = env.wc_path("w");

    crash_child(BackendKind::Git, env.store.root(), &wc, "sweep.step", cut, &["sweep"]);

    let what = format!("sweep.step {cut:?}");
    assert_eq!(records_state(env.reopen()), before, "{what}: a sweep moves no head");
    assert_consistent(&env.reopen(), &what);
    assert!(env.reopen().sweep().unwrap().ran, "{what}");
    write_records(env.reopen(), 1);
    assert_consistent(&env.reopen(), &what);
}

#[test]
fn a_crash_at_any_point_of_a_records_write_leaves_one_head_whose_records_read() {
    let points = RECORDS_POINTS.iter().flat_map(|point| CUTS.iter().map(move |cut| (*point, *cut)));
    each(points, |(point, cut)| records_crash(point, *cut));
}

/// The store's first records write, by a process cut once it published: its records read after any power cut.
#[test]
fn the_first_records_write_reads_after_a_power_cut_once_published() {
    let once = Env::new(BackendKind::Git);
    write_records(once.reopen(), 1);
    let published = records_state(once.reopen());
    each(UNFLUSHED, |&&left| {
        let env = Env::new(BackendKind::Git);
        let wc = env.wc_path("w");
        crash_child(BackendKind::Git, env.store.root(), &wc, "nodes.ordered#2", Cut::Power(left), &["records", "2"]);
        let what = format!("{left:?}");
        assert_eq!(records_state(env.reopen()), published, "{what}");
        assert_consistent(&env.reopen(), &what);
    });
}

/// A write cut once its nodes are renamed into a shard it made, the same write again finding them there, then a power
/// cut after that write's barrier: the head the retry published reads, so it made the shard's name durable before
/// naming the nodes in it.
#[test]
fn a_retry_that_finds_a_cut_writes_nodes_makes_their_names_durable_before_the_head_names_them() {
    let once = Env::new(BackendKind::Git);
    write_records(once.reopen(), 1);
    let published = records_state(once.reopen());
    each(UNFLUSHED, |&&left| {
        let env = Env::new(BackendKind::Git);
        let wc = env.wc_path("w");
        let runs: &[(&str, &[&str])] = &[("nodes.renamed", &["records", "1"]), ("nodes.ordered", &["records", "2"])];
        crash_children(&env, &wc, left, runs);
        let what = format!("{left:?}");
        assert_eq!(records_state(env.reopen()), published, "{what}");
        assert_consistent(&env.reopen(), &what);
    });
}

#[test]
fn a_crash_between_sweep_steps_keeps_every_named_node() {
    each(CUTS, |cut| sweep_crash(**cut));
}

store_test!(a_crash_at_any_point_of_a_snapshot_loses_nothing, |kind| {
    let points = SNAPSHOT_POINTS.iter().flat_map(|point| CUTS.iter().map(move |cut| (*point, *cut)));
    each(points, |(point, cut)| snapshot_crash(kind, point, *cut));
});

store_test!(a_crash_while_files_are_updated_loses_nothing, |kind| {
    let points = CHECKOUT_POINTS.iter().flat_map(|point| CUTS.iter().map(move |cut| (*point, *cut)));
    each(points, |(point, cut)| checkout_crash(kind, point, *cut));
});

#[test]
fn files_a_stopped_update_never_placed_stay_trunk_s_after_a_power_cut() {
    each(UNFLUSHED, |&&left| {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let root = env.store.root_commit_id();
        let files: &[(&str, Option<&[u8]>)] =
            &[(".gitignore", Some(b"build/\n")), ("a.txt", Some(b"a0\n")), ("c.txt", Some(b"c0\n"))];
        let base = env.store.write_change(&Rev::Commit(&root), files, "base", &p).unwrap();
        let wc = env.wc_path("w");
        env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&base.commit_id)), &p).unwrap();
        write(&wc, "build/out.o", "built\n");
        let moves: &[(&str, Option<&[u8]>)] =
            &[("a.txt", Some(b"a1\n")), ("build", Some(b"b\n")), ("c.txt", Some(b"c1\n"))];
        let trunk = env.store.write_change(&Rev::Commit(&base.commit_id), moves, "trunk", &p).unwrap();
        env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&trunk.commit_id), &p).unwrap();
        // It places a.txt and stops at the ignored `build/`; the next save takes a.txt in, and the power goes.
        assert!(env.store.update("w", &wc, &p).is_err());
        let cut_root = env.dir.path();
        let (before, journal) = (tree_under(cut_root), cut_root.with_extension("flush-journal"));
        run_killed(BackendKind::Git, env.store.root(), &wc, "wc.snapshot.after", &["snapshot"], &journal);
        power_cut(cut_root, &before, &journal, left);

        std::fs::rename(wc.join("build"), env.dir.path().join("build-moved-away")).unwrap();
        let store = env.reopen();
        store.update("w", &wc, &p).unwrap();
        for (path, want) in [("a.txt", "a1\n"), ("c.txt", "c1\n")] {
            assert_eq!(file(&wc, path).as_deref(), Some(want), "{left:?}: {path} on disk");
            let saved = store.read_file(&Rev::WorkingCopy("w"), path).unwrap();
            assert_eq!(saved.as_deref(), Some(want.as_bytes()), "{left:?}: {path} saved");
        }
    });
}

#[test]
fn a_file_an_update_took_away_stays_away_once_a_later_save_is_durable() {
    each(UNFLUSHED, |&&left| {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let root = env.store.root_commit_id();
        let files: &[(&str, Option<&[u8]>)] = &[("t.txt", Some(b"t0\n")), ("gone.txt", Some(b"g\n"))];
        let base = env.store.write_change(&Rev::Commit(&root), files, "trunk", &p).unwrap();
        let wc = env.wc_path("w");
        env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&base.commit_id)), &p).unwrap();
        let moves: &[(&str, Option<&[u8]>)] = &[("gone.txt", None)];
        let trunk = env.store.write_change(&Rev::Commit(&base.commit_id), moves, "moves", &p).unwrap();
        env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&trunk.commit_id), &p).unwrap();

        // An update ends; a later save makes everything before it durable, then the power goes.
        let cut_root = env.dir.path();
        let (before, journal) = (tree_under(cut_root), cut_root.with_extension("flush-journal"));
        run_killed(BackendKind::Git, env.store.root(), &wc, "wc.updated", &["update"], &journal);
        let later = ["write-snapshot", "later.txt", "l\n"];
        run_killed(BackendKind::Git, env.store.root(), &wc, "tx.publish.after", &later, &journal);
        power_cut(cut_root, &before, &journal, left);

        let store = env.reopen();
        store.update("w", &wc, &p).unwrap();
        assert_eq!(file(&wc, "gone.txt"), None, "{left:?}");
        assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "gone.txt").unwrap(), None, "{left:?}");
    });
}

#[test]
fn a_crash_at_any_point_of_a_carry_leaves_each_change_one_commit_and_the_save_can_be_redone() {
    each(TRANSACTION_POINTS.iter().flat_map(|point| CUTS.iter().map(move |cut| (*point, *cut))), |(point, cut)| {
        carry_crash(point, *cut)
    });
}

#[test]
fn a_crash_at_any_point_of_a_rebase_leaves_a_consistent_store() {
    each(TRANSACTION_POINTS.iter().flat_map(|point| CUTS.iter().map(move |cut| (*point, *cut))), |(point, cut)| {
        rebase_crash(point, *cut)
    });
}

#[test]
fn a_crash_during_an_import_leaves_a_consistent_store_and_the_import_can_be_redone() {
    // Before the import's operation is published, and after it, when every object it copied must be durable.
    each(
        ["import.fetched", "tx.publish.after"].iter().flat_map(|point| CUTS.iter().map(move |cut| (*point, *cut))),
        |(point, cut)| import_crash(point, *cut),
    );
}

#[test]
fn a_crash_while_keep_refs_are_folded_keeps_every_commit_reachable() {
    each(FOLD_POINTS.iter().flat_map(|point| CUTS.iter().map(move |cut| (*point, *cut))), |(point, cut)| {
        fold_crash(point, *cut)
    });
}

#[test]
fn a_child_that_fails_without_reaching_its_kill_point_is_not_taken_for_a_kill() {
    let env = Env::new(BackendKind::Git);
    let wc = env.wc_path("w");
    let child = |action: &[&str], point: &str| {
        Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
            .args(["git", &env.store.root().display().to_string(), "w", &wc.display().to_string()])
            .args(action)
            .env("LOOM_VCS_KILL_AT", point)
            .output()
            .unwrap()
    };
    // Fails on its own (no such working copy) before any kill point.
    let failed = child(&["snapshot"], "wc.snapshot.after");
    assert!(!failed.status.success());
    assert!(!killed_at(&failed, "wc.snapshot.after"), "{:?}", failed.status);
    // Killed, but at another point than the one asked about.
    env.store.add_working_copy("w", &wc, None, &prov("a")).unwrap();
    let killed = child(&["write-snapshot", "a.txt", "1\n"], "tx.publish.after");
    assert!(killed_at(&killed, "tx.publish.after"), "{:?}", killed.status);
    assert!(!killed_at(&killed, "tx.write.before"));
}

#[test]
fn an_import_never_runs_git_on_the_source_clone() {
    let env = Env::new(BackendKind::Git);
    let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
    source.commit(&[("a.txt", "a\n"), ("dir/b.txt", "b\n")], "first");
    let tip = source.commit(&[("a.txt", "a2\n")], "second");
    let (imported, calls) = loom_vcs_core::fault::record_git_calls(|| {
        env.store.import_git_ref(&source.path, "refs/heads/main", "main", &prov("import"))
    });
    assert_eq!(imported.unwrap().commit_id, tip);
    let clone = source.path.display().to_string();
    assert!(!calls.is_empty(), "git ran on the store's own repository");
    for call in &calls {
        assert!(!call.contains(&clone), "git ran with the clone: {call}");
    }
    assert_eq!(env.store.read_file(&Rev::Bookmark("main"), "dir/b.txt").unwrap().unwrap(), b"b\n");
    // A second import of the same history copies nothing new and still finds every object.
    source.commit(&[("c.txt", "c\n")], "third");
    let next = env.store.import_git_ref(&source.path, "refs/heads/main", "main2", &prov("import")).unwrap();
    assert_eq!(env.store.read_file(&Rev::Commit(&next.commit_id), "a.txt").unwrap().unwrap(), b"a2\n");
}

#[test]
fn a_bundle_import_cut_after_it_publishes_keeps_every_object_it_brought() {
    each(UNFLUSHED, |&&left| {
        let other = Env::with_seed(BackendKind::Git, 11);
        let p = prov("b");
        let base =
            other.store.write_change(&Rev::Commit(&other.store.root_commit_id()), &[("a.txt", Some(b"a\n"))], "a", &p);
        let tip = other.store.write_change(&Rev::Commit(&base.unwrap().commit_id), &[("b.txt", Some(b"b\n"))], "b", &p);
        let tip = tip.unwrap();
        let bundle = other.dir.path().join("changes.bundle");
        other.store.bundle_export(&Rev::Commit(&tip.commit_id), &[], &bundle).unwrap();
        let env = Env::new(BackendKind::Git);
        let wc = env.wc_path("w");
        let file = bundle.display().to_string();

        crash_child(
            BackendKind::Git,
            env.store.root(),
            &wc,
            "tx.publish.after",
            Cut::Power(left),
            &["bundle-import", &file],
        );

        let store = env.reopen();
        assert_consistent(&store, "bundle import");
        assert_eq!(store.read_file(&Rev::Commit(&tip.commit_id), "b.txt").unwrap().unwrap(), b"b\n");
    });
}

/// A store `other` holding one change with `files`, and a bundle of it.
fn bundle_of(files: &[(&str, &str)]) -> (Env, ChangeInfo, String) {
    let other = Env::with_seed(BackendKind::Git, 11);
    let files: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, t)| (*p, Some(t.as_bytes()))).collect();
    let root = other.store.root_commit_id();
    let change = other.store.write_change(&Rev::Commit(&root), &files, "bundled", &prov("b")).unwrap();
    let bundle = other.dir.path().join("changes.bundle");
    other.store.bundle_export(&Rev::Commit(&change.commit_id), &[], &bundle).unwrap();
    (other, change, bundle.display().to_string())
}

#[test]
fn an_import_redone_after_a_kill_keeps_every_object_once_it_publishes() {
    // The first attempt installed the objects and died; the second finds them there and copies nothing.
    each(cuts_at(&["import.fetched", "tx.publish.before"]), |&(first, left)| {
        let env = Env::new(BackendKind::Git);
        let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
        source.commit(&[("a.txt", "a\n")], "first");
        let tip = source.commit(&[("b.txt", "b\n")], "second");
        let src = source.path.display().to_string();
        let import: &[&str] = &["import", &src, "refs/heads/main", "t"];

        crash_children(&env, &env.wc_path("w"), left, &[(first, import), ("tx.publish.after", import)]);

        let store = env.reopen();
        assert_eq!(store.show(&Rev::Bookmark("t")).unwrap().commit_id, tip, "{first}");
        for (path, text) in [("a.txt", b"a\n"), ("b.txt", b"b\n")] {
            assert_eq!(store.read_file(&Rev::Bookmark("t"), path).unwrap().unwrap(), text, "{first}: {path}");
        }
        assert_consistent(&store, first);
    });
}

#[test]
fn a_bundle_import_redone_after_a_kill_keeps_every_object_once_it_publishes() {
    each(UNFLUSHED, |&&left| {
        let (_other, change, bundle) = bundle_of(&[("a.txt", "a\n")]);
        let env = Env::new(BackendKind::Git);
        let import: &[&str] = &["bundle-import", &bundle];

        crash_children(&env, &env.wc_path("w"), left, &[("tx.publish.before", import), ("tx.publish.after", import)]);

        let store = env.reopen();
        assert_eq!(store.read_file(&Rev::Commit(&change.commit_id), "a.txt").unwrap().unwrap(), b"a\n");
        assert_consistent(&store, "bundle import redone");
    });
}

#[test]
fn a_change_whose_content_only_an_unfinished_import_brought_keeps_it_once_it_publishes() {
    each(UNFLUSHED, |&&left| {
        // The snapshot's file is already in the pack the killed import left, so the snapshot writes no object for it.
        let env = Env::new(BackendKind::Git);
        let wc = env.wc_path("w");
        env.store.add_working_copy("w", &wc, None, &prov("a")).unwrap();
        let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
        source.commit(&[("a.txt", "shared\n")], "first");
        let src = source.path.display().to_string();

        crash_children(
            &env,
            &wc,
            left,
            &[
                ("import.fetched", &["import", &src, "refs/heads/main", "t"]),
                ("tx.publish.after", &["write-snapshot", "a.txt", "shared\n"]),
            ],
        );

        let store = env.reopen();
        assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"shared\n");
        assert_consistent(&store, "snapshot after a killed import");
    });
}

#[test]
fn an_import_keeps_objects_a_killed_snapshot_had_already_written() {
    each(cuts_at(&["tx.publish.before", "flush.moved"]), |(point, left)| {
        // The killed snapshot left the import's blob and tree as loose files whose names nobody flushed; the import
        // finds them in the store and does not copy them.
        let env = Env::new(BackendKind::Git);
        let wc = env.wc_path("w");
        env.store.add_working_copy("w", &wc, None, &prov("a")).unwrap();
        let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
        let tip = source.commit(&[("dir/b.txt", "b\n")], "first");
        std::fs::create_dir_all(wc.join("dir")).unwrap();
        let src = source.path.display().to_string();

        crash_children(
            &env,
            &wc,
            *left,
            &[
                (point, &["write-snapshot", "dir/b.txt", "b\n"]),
                ("tx.publish.after", &["import", &src, "refs/heads/main", "t"]),
            ],
        );

        let store = env.reopen();
        assert_eq!(store.show(&Rev::Bookmark("t")).unwrap().commit_id, tip);
        assert_eq!(store.read_file(&Rev::Bookmark("t"), "dir/b.txt").unwrap().unwrap(), b"b\n");
        assert_consistent(&store, "import after a killed snapshot");
    });
}

#[test]
fn a_bundle_import_keeps_commits_a_killed_writer_had_already_written() {
    each(UNFLUSHED, |&&left| {
        // The killed writer left the bundle's very commit in the store, where nobody made sure of its names.
        let env = Env::new(BackendKind::Git);
        let root = env.store.root();
        let wc = env.wc_path("w");
        let before = tree_under(root);
        let journal = root.with_extension("flush-journal");
        let write = ["write", &env.store.root_commit_id(), "a.txt", "a\n"];
        run_killed(BackendKind::Git, root, &wc, "head.rename.before", &write, &journal);

        let bridge = env.store.git_dir();
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("--git-dir").arg(&bridge).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        let refs = git(&["for-each-ref", "--format=%(objectname)", "refs/jj/keep/"]);
        let written = refs.lines().find(|id| !git(&["ls-tree", id]).is_empty());
        let written = written.expect("the killed writer's commit").to_string();
        let bundle = env.dir.path().join("same.bundle").display().to_string();
        let tip = format!("refs/loom-vcs/bundle/{written}");
        git(&["update-ref", &tip, &written]);
        git(&["bundle", "create", "--quiet", &bundle, &tip]);
        git(&["update-ref", "-d", &tip]);
        run_killed(BackendKind::Git, root, &wc, "tx.publish.after", &["bundle-import", &bundle], &journal);
        power_cut(root, &before, &journal, left);

        let store = env.reopen();
        assert_eq!(store.read_file(&Rev::Commit(&written), "a.txt").unwrap().unwrap(), b"a\n");
    });
}

#[test]
fn packing_keeps_a_loose_object_until_its_packed_copy_is_durable() {
    each(UNFLUSHED, |&&left| {
        // A published change's file is loose in the store. A killed bundle import left a second copy of it in a pack
        // nobody flushed; packing may then drop the loose copy only once that pack is durable.
        let (_other, _, bundle) = bundle_of(&[("theirs.txt", "shared\n")]);
        let env = Env::new(BackendKind::Git);
        let root = env.store.root_commit_id();
        let files: &[(&str, Option<&[u8]>)] = &[("mine.txt", Some(b"shared\n"))];
        let mine = env.store.write_change(&Rev::Commit(&root), files, "mine", &prov("a")).unwrap();

        crash_children(
            &env,
            &env.wc_path("w"),
            left,
            &[("tx.publish.before", &["bundle-import", &bundle]), ("maintain.pruned", &["maintain"])],
        );

        let store = env.reopen();
        assert_eq!(store.read_file(&Rev::Commit(&mine.commit_id), "mine.txt").unwrap().unwrap(), b"shared\n");
        assert_consistent(&store, "packing after a killed bundle import");
    });
}

#[test]
fn the_first_keep_ref_and_the_first_archive_ref_survive_a_power_cut() {
    each(UNFLUSHED, |&&left| {
        // A new store has no `refs/jj` yet: the child's write creates it, and the first fold creates `refs/loom-vcs`.
        let env = Env::new(BackendKind::Git);
        let wc = env.wc_path("w");
        assert!(!env.store.git_dir().join("refs/jj").exists());

        crash_child(BackendKind::Git, env.store.root(), &wc, "tx.publish.after", Cut::Power(left), &["add"]);
        // Checked before the engine reads anything: jj recreates a keep ref when it next reads the commit, which would
        // hide the loss from a later check while leaving a window with no root.
        let keep = env.store.git_dir().join("refs/jj/keep");
        assert!(keep.read_dir().map(|d| d.count()).unwrap_or(0) > 0, "the published commit's keep ref survived");
        let store = env.reopen();
        let registered = store.show(&Rev::WorkingCopy("w")).unwrap();
        assert_consistent(&store, "first write");
        let who = store.provenance(&Rev::WorkingCopy("w")).unwrap();
        assert_eq!(who.get("loom-vcs.via").map(String::as_str), Some("crash-child"), "who wrote it survived");
        drop(store);

        assert!(!env.store.git_dir().join("refs/loom-vcs").exists());
        crash_child(BackendKind::Git, env.store.root(), &wc, "fold.done", Cut::Power(left), &["fold"]);
        let store = env.reopen();
        assert_consistent(&store, "first fold");
        assert_eq!(store.show(&Rev::Commit(&registered.commit_id)).unwrap(), registered);
    });
}

#[test]
fn a_fold_after_a_killed_writer_never_archives_objects_that_a_power_cut_loses() {
    each(UNFLUSHED, |&&left| {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let wc = env.wc_path("w");
        env.store.add_working_copy("w", &wc, None, &p).unwrap();
        write(&wc, "a.txt", "1\n");
        env.store.snapshot("w", &wc, &p).unwrap();
        let root = env.store.root();
        let before = tree_under(root);
        let journal = root.with_extension("flush-journal");
        let _ = std::fs::remove_file(&journal);

        // The writer dies with its commit's objects and keep ref written but never flushed; the fold that follows sees
        // them and archives them; then the power goes.
        run_killed(BackendKind::Git, root, &wc, "tx.publish.before", &["write-snapshot", "b.txt", "2\n"], &journal);
        run_killed(BackendKind::Git, root, &wc, "fold.done", &["fold"], &journal);
        power_cut(root, &before, &journal, left);

        let store = env.reopen();
        assert_consistent(&store, "fold after a killed writer");
        assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"1\n");
    });
}

#[test]
fn a_power_cut_while_loose_objects_are_packed_loses_no_object() {
    each(cuts_at(&["maintain.packed", "maintain.pruned"]), |&(point, left)| {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let wc = env.wc_path("w");
        env.store.add_working_copy("w", &wc, None, &p).unwrap();
        let mut saved = vec![];
        for i in 0..5 {
            write(&wc, &format!("f{i}.txt"), format!("{i}\n"));
            saved.push(env.store.snapshot("w", &wc, &p).unwrap().change.commit_id);
        }

        crash_child(BackendKind::Git, env.store.root(), &wc, point, Cut::Power(left), &["maintain"]);

        let store = env.reopen();
        assert_consistent(&store, point);
        for (i, id) in saved.iter().enumerate() {
            let name = format!("f{i}.txt");
            assert_eq!(
                store.read_file(&Rev::Commit(id), &name).unwrap().unwrap(),
                format!("{i}\n").as_bytes(),
                "{point}"
            );
        }
    });
}

#[test]
fn a_power_cut_after_a_store_is_made_leaves_a_store_that_opens() {
    each(UNFLUSHED, |&&left| {
        let dir = loom_vcs_fixtures::scratch();
        let parent = dir.path().join("p");
        std::fs::create_dir_all(&parent).unwrap();
        // A first use makes the directory stores are kept in along with the store.
        let store = parent.join("data/stores/store");
        let wc = dir.path().join("w");

        crash_child_in(&parent, BackendKind::Git, &store, &wc, "store.init.after", Cut::Power(left), &["init"]);

        let opened = Repo::open(&store, &common::opts(1)).expect("a store that finished being made opens");
        assert_consistent(&opened, "init");
        let c =
            opened.write_change(&Rev::Commit(&opened.root_commit_id()), &[("f", Some(b"x"))], "c", &prov("a")).unwrap();
        assert_eq!(opened.read_file(&Rev::Commit(&c.commit_id), "f").unwrap().unwrap(), b"x");
    });
}

#[test]
fn a_working_copy_cut_while_it_is_made_is_whole_once_it_exists() {
    each(cuts_at(&["tx.publish.before", "tx.publish.after"]), |&(point, left)| {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let files = [("a.txt", Some(&b"x\n"[..])), ("dir/b.txt", Some(&b"x\n"[..]))];
        let x = env.store.write_change(&Rev::Commit(&env.store.root_commit_id()), &files, "x", &p).unwrap();
        let wc = env.wc_path("w");
        std::fs::create_dir_all(&wc).unwrap();
        // The copy's files and its directory's name are under the test's directory, beside the store.
        let root = env.dir.path();
        crash_child_in(root, BackendKind::Git, env.store.root(), &wc, point, Cut::Power(left), &["add", &x.commit_id]);

        let store = env.reopen();
        if point == "tx.publish.before" {
            assert!(store.show(&Rev::WorkingCopy("w")).is_err(), "not made yet");
            store.add_working_copy("w", &wc, Some(&Rev::Commit(&x.commit_id)), &p).unwrap();
        }
        assert_eq!(file(&wc, "a.txt").as_deref(), Some("x\n"), "{point}");
        assert_eq!(file(&wc, "dir/b.txt").as_deref(), Some("x\n"), "{point}");
        assert_eq!(store.snapshot("w", &wc, &p).unwrap().op_id, None, "{point}: nothing is taken for an edit");
        assert_consistent(&store, point);
    });
}

#[test]
fn a_fold_flushes_what_it_archives_and_not_the_whole_store() {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let wc = env.wc_path("w");
    let root = env.store.root_commit_id();
    let write = |parent: &str, text: &str| {
        env.store.write_change(&Rev::Commit(parent), &[("f", Some(text.as_bytes()))], text, &p).unwrap().commit_id
    };
    let old = write(&root, "old");
    env.store.fold_keep_refs().unwrap();
    let new = write(&old, "new");

    let journal = env.dir.path().join("journal");
    run_killed(BackendKind::Git, env.store.root(), &wc, "fold.done", &["fold"], &journal);

    let flushed = std::fs::read_to_string(&journal).unwrap();
    let object = |commit: &str| format!("objects/{}/{}", &commit[..2], &commit[2..]);
    assert!(!flushed.contains(&object(&old)), "already durable");
    let store = env.reopen();
    assert_eq!(store.keep_ref_count().unwrap(), 0);
    store.show(&Rev::Commit(&new)).unwrap();
    assert_consistent(&store, "fold");
}

#[test]
fn the_power_cut_model_undoes_what_was_not_made_durable() {
    use loom_vcs_core::fault::{Flushed, journal_flush};
    use std::fs::{create_dir_all, remove_file, rename, write};
    // The journal is named through the environment, so the writes run in a process of their own.
    if std::env::var_os("LOOM_VCS_FLUSH_LOG").is_none() {
        let dir = loom_vcs_fixtures::scratch();
        for left in UNFLUSHED {
            let root = dir.path().join(format!("{left:?}"));
            create_dir_all(root.join("d")).unwrap();
            for name in ["kept", "changed", "grown", "removed", "replaced", "renamed"] {
                write(root.join("d").join(name), "old.").unwrap();
            }
            for (dir, name) in [("copies/c", "gone.txt"), ("store/wc/w", "record")] {
                create_dir_all(root.join(dir)).unwrap();
                write(root.join(dir).join(name), "old.").unwrap();
            }
            let (before, journal) = (tree_under(&root), root.with_extension("journal"));
            let out = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "the_power_cut_model_undoes_what_was_not_made_durable"])
                .current_dir(&root)
                .env("LOOM_VCS_FLUSH_LOG", &journal)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
            power_cut(&root, &before, &journal, *left);
            let read = |p: &str| std::fs::read_to_string(root.join(p)).ok();
            // What an unflushed new file that held "new." is left with.
            let gone = matches!(left, Unflushed::Gone | Unflushed::Reordered);
            let torn = match left {
                Unflushed::Gone | Unflushed::Reordered => None,
                Unflushed::Empty => Some(""),
                Unflushed::Half => Some("ne"),
            };
            assert_eq!(read("d/kept").as_deref(), Some("new."), "{left:?}: content and name flushed");
            assert_eq!(read("d/moved").as_deref(), Some("new."), "{left:?}: flushed under its first name");
            assert_eq!(read("d/removed"), None, "{left:?}: the worst case for a removal");
            assert_eq!(read("d/unflushed").as_deref(), torn, "{left:?}");
            assert_eq!(read("d/named").as_deref(), torn.or(Some("")), "{left:?}: its name alone was flushed");
            assert_eq!(read("d/late").as_deref(), torn.or(Some("")), "{left:?}: no barrier after the flush");
            let replaced = if gone { Some("old.") } else { torn };
            assert_eq!(read("d/replaced").as_deref(), replaced, "{left:?}: an unflushed file took the name");
            let grown = if *left == Unflushed::Half { "old.ne" } else { "old." };
            assert_eq!(read("d/grown").as_deref(), Some(grown), "{left:?}: appended to");
            assert_eq!(read("d/n1/n2/f").as_deref(), Some("new."), "{left:?}: every directory above was flushed");
            let lost = if gone { None } else { Some("new.") };
            assert_eq!(read("d/m1/m2/f").as_deref(), lost, "{left:?}: the entry of m2 in m1 was not");
            let (old_name, new_name) = if gone { (Some("old."), None) } else { (None, Some("old.")) };
            assert_eq!(
                (read("d/renamed").as_deref(), read("d/elsewhere").as_deref()),
                (old_name, new_name),
                "{left:?}"
            );
            // A copy's disk is fenced on its own, and some orders keep later work and lose earlier work.
            let reordered = *left == Unflushed::Reordered;
            assert_eq!(read("copies/c/gone.txt"), None, "{left:?}: a removal on a copy's disk");
            let new_dir = *left != Unflushed::Gone;
            assert_eq!(root.join("copies/c/newdir").is_dir(), new_dir, "{left:?}: a new directory there");
            assert_eq!(read("copies/c/newdir/f").as_deref(), torn, "{left:?}: a new file there");
            let record = if reordered { Some("old.") } else { None };
            assert_eq!(read("store/wc/w/record").as_deref(), record, "{left:?}: flushed but not fenced");
        }
        return;
    }
    let here = std::env::current_dir().unwrap();
    let d = here.join("d");
    let file = |name: &str| {
        journal_flush(Flushed::File, &d.join(name));
    };
    let dir = |name: &str| {
        journal_flush(Flushed::Dir, &d.join(name));
    };
    for new_dir in ["n1/n2", "m1/m2"] {
        create_dir_all(d.join(new_dir)).unwrap();
        write(d.join(new_dir).join("f"), "new.").unwrap();
        file(&format!("{new_dir}/f"));
        dir(new_dir);
    }
    dir("n1");
    for name in ["kept", "first", "named", "late"] {
        write(d.join(name), "new.").unwrap();
    }
    file("kept");
    file("first");
    rename(d.join("first"), d.join("moved")).unwrap();
    remove_file(d.join("removed")).unwrap();
    dir("");
    journal_flush(Flushed::Barrier, &d);
    write(d.join("unflushed"), "new.").unwrap();
    rename(d.join("renamed"), d.join("elsewhere")).unwrap();
    write(d.join("other"), "new.").unwrap();
    rename(d.join("other"), d.join("replaced")).unwrap();
    std::io::Write::write_all(&mut std::fs::OpenOptions::new().append(true).open(d.join("grown")).unwrap(), b"new.")
        .unwrap();
    file("late");
    let (copy, state) = (here.join("copies/c"), here.join("store/wc/w"));
    remove_file(copy.join("gone.txt")).unwrap();
    create_dir_all(copy.join("newdir")).unwrap();
    write(copy.join("newdir/f"), "new.").unwrap();
    remove_file(state.join("record")).unwrap();
    journal_flush(Flushed::Dir, &state);
}

/// The commits that only the keep refs of a killed child name: what someone recovering its work would find.
fn left_unpublished(env: &Env) -> Vec<String> {
    let keep = env.store.git_dir().join("refs/jj/keep");
    let left = keep.read_dir().into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned());
    let heads = env.store.visible_heads().unwrap();
    left.filter(|id| !heads.contains(id)).collect()
}

#[test]
fn what_a_power_cut_left_of_imports_blocks_no_later_import_packing_or_check() {
    each(UNFLUSHED, |&&left| {
        let (_other, change, bundle) = bundle_of(&[("theirs.txt", "theirs\n")]);
        let env = Env::new(BackendKind::Git);
        let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
        source.commit(&[("a.txt", "a\n")], "first");
        let src = source.path.display().to_string();
        let root = env.store.root_commit_id();

        crash_children(
            &env,
            &env.wc_path("w"),
            left,
            &[
                ("tx.publish.after", &["import", &src, "refs/heads/main", "t"]),
                ("tx.publish.after", &["write", &root, "mine.txt", "mine\n"]),
            ],
        );

        let store = env.reopen();
        store.bundle_import(Path::new(&bundle), &prov("b")).unwrap();
        assert_eq!(store.read_file(&Rev::Commit(&change.commit_id), "theirs.txt").unwrap().unwrap(), b"theirs\n");
        store.maintain().unwrap();
        assert_consistent(&store, "after imports cut short");
    });
}

#[test]
fn a_commit_an_earlier_import_brought_stays_reachable_when_its_branch_is_rewritten() {
    each(UNFLUSHED, |&&left| {
        let env = Env::new(BackendKind::Git);
        let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
        let base = source.commit(&[("a.txt", "a\n")], "base");
        source.commit(&[("b.txt", "first\n")], "first");
        let src = source.path.display().to_string();
        let import: &[&str] = &["import", &src, "refs/heads/main", "t"];
        let root = env.store.root();
        let before = tree_under(root);
        let journal = root.with_extension("flush-journal");
        run_killed(BackendKind::Git, root, &env.wc_path("w"), "tx.publish.after", import, &journal);
        source.git(&["reset", "--quiet", "--hard", &base]);
        source.commit(&[("b.txt", "second\n")], "second");
        run_killed(BackendKind::Git, root, &env.wc_path("w"), "tx.publish.after", import, &journal);
        power_cut(root, &before, &journal, left);
        assert_consistent(&env.reopen(), "an import of a rewritten branch");
    });
}

#[test]
fn a_commit_no_operation_published_is_not_built_on() {
    for point in ["tx.publish.before", "flush.objects.after", "head.rename.before"] {
        let env = Env::new(BackendKind::Git);
        let root = env.store.root_commit_id();
        let wc = env.wc_path("w");
        crash_child(BackendKind::Git, env.store.root(), &wc, point, Cut::Kill, &["write", &root, "x.txt", "x\n"]);
        for left in left_unpublished(&env) {
            let store = env.reopen();
            let built = store.write_change(&Rev::Commit(&left), &[("y.txt", Some(b"y\n"))], "on it", &prov("a"));
            assert!(built.is_err(), "{point}: its own parent may not outlive a power cut");
            assert!(store.add_working_copy("w2", &env.wc_path("w2"), Some(&Rev::Commit(&left)), &prov("a")).is_err());
        }
        assert_consistent(&env.reopen(), point);
    }
}

#[test]
fn an_operation_that_was_never_published_is_neither_undone_nor_restored() {
    let env = Env::new(BackendKind::Git);
    let root = env.store.root_commit_id();
    let operations = || -> Vec<String> {
        let dir = env.store.root().join("repo/op_store/operations");
        dir.read_dir().unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()
    };
    let before = operations();
    let wc = env.wc_path("w");
    let child: &[&str] = &["write", &root, "x.txt", "x\n"];
    crash_child(BackendKind::Git, env.store.root(), &wc, "head.rename.before", Cut::Kill, child);
    let left = operations().into_iter().find(|id| !before.contains(id)).expect("the killed child's operation");
    let store = env.reopen();
    let heads = store.visible_heads().unwrap();
    let to = store.undo_to(&left, false, &common::NoLandings, &prov("a"));
    let undone = store.undo(UndoTarget::Op(&left), &common::NoLandings, &prov("a"));
    for (what, done) in [("undo --to", to.map(drop)), ("undo", undone.map(drop))] {
        assert!(matches!(done, Err(loom_vcs_core::Error::NotFound(_))), "{what} took an operation nobody published");
    }
    assert_eq!(store.visible_heads().unwrap(), heads);
}

#[test]
fn a_store_cut_while_it_is_made_does_not_block_making_it_again() {
    for point in ["write_atomic.rename.before", "store.init.before"] {
        let dir = loom_vcs_fixtures::scratch();
        let store = dir.path().join("store");
        let wc = dir.path().join("w");
        run_killed(BackendKind::Git, &store, &wc, point, &["init"], &dir.path().join("journal"));
        let made = Repo::init(&store, BackendKind::Git, &common::opts(1)).unwrap_or_else(|e| panic!("{point}: {e}"));
        assert_consistent(&made, point);
    }
}

/// A store that may fetch from and push to a local bare remote holding one branch, `main`, from a teammate's clone.
struct Remote {
    env: Env,
    remote: loom_vcs_fixtures::git::Repo,
    teammate: loom_vcs_fixtures::git::Repo,
}

impl Remote {
    fn new() -> Self {
        let env = Env::new(BackendKind::Git);
        let remote = loom_vcs_fixtures::git::Repo::init_bare(&env.dir.path().join("remote.git"));
        let teammate = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("teammate"));
        teammate.commit(&[("a.txt", "a\n")], "first");
        teammate.git(&["remote", "add", "origin", &remote.path.display().to_string()]);
        teammate.git(&["push", "--quiet", "origin", "main"]);
        env.store.authorize_local_remote(&remote.path).unwrap();
        Self { env, remote, teammate }
    }

    fn url(&self) -> String {
        self.remote.path.display().to_string()
    }

    fn remote_branch(&self, branch: &str) -> Option<String> {
        let name = format!("refs/heads/{branch}");
        let out = self.remote.command().args(["rev-parse", "--verify", "--quiet", &name]).output().unwrap();
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn bridge_ref(&self, name: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(self.env.store.git_dir())
            .args(["rev-parse", "--verify", "--quiet", name])
            .output()
            .unwrap();
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

#[test]
fn a_fetch_cut_after_it_publishes_keeps_every_object_it_brought() {
    each(UNFLUSHED, |&&left| {
        let r = Remote::new();
        let tip = r.teammate.commit(&[("b.txt", "b\n")], "second");
        r.teammate.git(&["push", "--quiet", "origin", "main"]);
        let wc = r.env.wc_path("w");

        crash_child(
            BackendKind::Git,
            r.env.store.root(),
            &wc,
            "tx.publish.after",
            Cut::Power(left),
            &["fetch", "origin", &r.url()],
        );

        let store = r.env.reopen();
        assert_consistent(&store, "fetch");
        assert_eq!(store.read_file(&Rev::Commit(&tip), "b.txt").unwrap().unwrap(), b"b\n");
    });
}

#[test]
fn a_refused_tip_keeps_its_ref_through_a_power_cut() {
    each(UNFLUSHED, |&&left| {
        let r = Remote::new();
        let blob = r.teammate.out(&["rev-parse", "HEAD:a.txt"]);
        let mut raw = vec![];
        for _ in 0..2 {
            raw.extend_from_slice(b"100644 a.txt\0");
            raw.extend((0..20).map(|i| u8::from_str_radix(&blob[i * 2..i * 2 + 2], 16).unwrap()));
        }
        let tree = r.teammate.git_stdin(&["hash-object", "-t", "tree", "-w", "--literally", "--stdin"], &raw);
        let bad = r.teammate.out(&["commit-tree", &tree, "-p", "HEAD", "-m", "twice"]);
        r.teammate.git(&["push", "--quiet", "origin", &format!("{bad}:refs/heads/odd")]);
        let wc = r.env.wc_path("w");

        crash_child(
            BackendKind::Git,
            r.env.store.root(),
            &wc,
            "fetch.named",
            Cut::Power(left),
            &["fetch", "origin", &r.url()],
        );

        let refused = format!("refs/loom-vcs/refused/remotes/origin/odd/{bad}");
        assert_eq!(r.bridge_ref(&refused).as_deref(), Some(bad.as_str()), "kept, as the report says");
        let store = r.env.reopen();
        assert_consistent(&store, "refused fetch");
    });
}

#[test]
fn a_fetch_killed_before_it_publishes_imports_the_same_tips_when_run_again() {
    let r = Remote::new();
    let tip = r.teammate.commit(&[("b.txt", "b\n")], "second");
    r.teammate.git(&["push", "--quiet", "origin", "main"]);
    let wc = r.env.wc_path("w");

    crash_child(BackendKind::Git, r.env.store.root(), &wc, "fetch.named", Cut::Kill, &["fetch", "origin", &r.url()]);

    let store = r.env.reopen();
    let report = store.fetch("origin", &r.url(), &prov("a")).unwrap();
    assert_eq!(report.updated, vec![("main".to_string(), tip.clone())], "the tip is imported, not skipped");
    assert_eq!(store.read_file(&Rev::Commit(&tip), "b.txt").unwrap().unwrap(), b"b\n");
    assert_consistent(&store, "fetch again");
}

#[test]
fn a_push_cut_after_it_reaches_the_remote_kept_the_old_head_and_completes_on_retry() {
    each(UNFLUSHED, |&&left| {
        let r = Remote::new();
        let p = prov("a");
        r.env.store.fetch("origin", &r.url(), &p).unwrap();
        let main = r.bridge_ref("refs/remotes/origin/main").unwrap();
        let first = r.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"1\n"))], "work", &p).unwrap();
        r.env.store.push("origin", &r.url(), "work", &Rev::Commit(&first.commit_id), &[], &p).unwrap();
        let second = r.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"2\n"))], "work v2", &p).unwrap();
        let wc = r.env.wc_path("w");

        crash_child(
            BackendKind::Git,
            r.env.store.root(),
            &wc,
            "push.sent",
            Cut::Power(left),
            &["push", "origin", &r.url(), "work", &second.commit_id],
        );

        assert_eq!(
            r.bridge_ref(&format!("refs/loom-vcs/keep/work/{}", first.commit_id)).as_deref(),
            Some(first.commit_id.as_str()),
            "kept before the push"
        );
        let store = r.env.reopen();
        let retried = store.push("origin", &r.url(), "work", &Rev::Commit(&second.commit_id), &[], &p).unwrap();
        assert_eq!(retried.commit, second.commit_id);
        assert_eq!(r.bridge_ref("refs/remotes/origin/work").as_deref(), Some(second.commit_id.as_str()));
        assert_consistent(&store, "push retried");
    });
}

/// A working copy `w` whose change is ready to push, on top of the remote's `main`.
fn change_to_push(r: &Remote) -> (std::path::PathBuf, loom_vcs_core::engine::ChangeInfo) {
    let p = prov("a");
    r.env.store.fetch("origin", &r.url(), &p).unwrap();
    let main = r.bridge_ref("refs/remotes/origin/main").unwrap();
    let wc = r.env.wc_path("w");
    r.env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&main)), &p).unwrap();
    write(&wc, "w.txt", "1\n");
    r.env.store.snapshot("w", &wc, &p).unwrap();
    let change = r.env.store.describe("w", "work", &p).unwrap();
    (wc, change)
}

fn push_killed(r: &Remote, point: &str, cut: Cut, commit: &str) {
    let action = ["push", "origin", &r.url(), "work", commit];
    crash_child(BackendKind::Git, r.env.store.root(), &r.env.wc_path("other"), point, cut, &action);
}

#[test]
fn a_push_killed_after_it_landed_never_blocks_the_next_push_of_the_changed_commit() {
    for cut in CUTS {
        for new_branch in [true, false] {
            for fetch_between in [true, false] {
                let what = format!("{cut:?}, new branch {new_branch}, fetch between {fetch_between}");
                let r = Remote::new();
                let p = prov("a");
                let (_, mut change) = change_to_push(&r);
                if !new_branch {
                    r.env.store.push("origin", &r.url(), "work", &Rev::Commit(&change.commit_id), &[], &p).unwrap();
                    change = r.env.store.describe("w", "work v2", &p).unwrap();
                }
                push_killed(&r, "push.sent", *cut, &change.commit_id);
                assert_eq!(r.remote_branch("work").as_deref(), Some(change.commit_id.as_str()), "{what}: landed");

                let store = r.env.reopen();
                let next = store.describe("w", "work, edited since", &p).unwrap();
                if fetch_between {
                    store.fetch("origin", &r.url(), &p).unwrap();
                    assert_eq!(store.change_commits(&next.change_id).unwrap(), vec![next.commit_id.clone()], "{what}");
                }
                let pushed = store.push("origin", &r.url(), "work", &Rev::Commit(&next.commit_id), &[], &p);
                let pushed = pushed.unwrap_or_else(|e| panic!("{what}: {e}"));
                assert_eq!(pushed.replaced.as_deref(), Some(change.commit_id.as_str()), "{what}");
                assert_eq!(r.remote_branch("work").as_deref(), Some(next.commit_id.as_str()), "{what}");
                assert_eq!(store.change_commits(&next.change_id).unwrap(), vec![next.commit_id], "{what}");
                assert_consistent(&store, &what);
            }
        }
    }
}

#[test]
fn a_push_killed_before_it_is_sent_gives_no_right_to_what_a_teammate_puts_there() {
    for teammate_takes_the_name in [false, true] {
        let r = Remote::new();
        let p = prov("a");
        let (_, change) = change_to_push(&r);
        push_killed(&r, "push.intended", Cut::Kill, &change.commit_id);
        assert_eq!(r.remote_branch("work"), None, "nothing was sent");
        let theirs = r.teammate.commit(&[("t.txt", "t\n")], "theirs");
        if teammate_takes_the_name {
            r.teammate.git(&["push", "--quiet", "origin", "main:refs/heads/work"]);
        }
        let store = r.env.reopen();
        store.fetch("origin", &r.url(), &p).unwrap();
        let next = store.describe("w", "work, edited since", &p).unwrap();
        let pushed = store.push("origin", &r.url(), "work", &Rev::Commit(&next.commit_id), &[], &p);
        if teammate_takes_the_name {
            assert!(pushed.unwrap_err().to_string().contains("someone else put there"));
            assert_eq!(r.remote_branch("work"), Some(theirs));
        } else {
            pushed.unwrap();
            assert_eq!(r.remote_branch("work"), Some(next.commit_id));
        }
    }
}

#[test]
fn a_push_killed_before_it_is_sent_leaves_what_this_store_pushed_before_its_own() {
    let r = Remote::new();
    let p = prov("a");
    let (_, change) = change_to_push(&r);
    r.env.store.push("origin", &r.url(), "work", &Rev::Commit(&change.commit_id), &[], &p).unwrap();
    let never = r.env.store.describe("w", "work v2", &p).unwrap();
    push_killed(&r, "push.intended", Cut::Kill, &never.commit_id);
    assert_eq!(r.remote_branch("work"), Some(change.commit_id));
    let store = r.env.reopen();
    let next = store.describe("w", "work v3", &p).unwrap();
    store.push("origin", &r.url(), "work", &Rev::Commit(&next.commit_id), &[], &p).unwrap();
    assert_eq!(r.remote_branch("work"), Some(next.commit_id));
}

#[test]
fn a_push_killed_after_it_landed_is_still_this_stores_own_when_the_next_one_is_killed_too() {
    let r = Remote::new();
    let p = prov("a");
    let (_, landed) = change_to_push(&r);
    push_killed(&r, "push.sent", Cut::Kill, &landed.commit_id);
    let never = r.env.store.describe("w", "work v2", &p).unwrap();
    push_killed(&r, "push.intended", Cut::Kill, &never.commit_id);
    assert_eq!(r.remote_branch("work"), Some(landed.commit_id));
    let store = r.env.reopen();
    let next = store.describe("w", "work v3", &p).unwrap();
    store.push("origin", &r.url(), "work", &Rev::Commit(&next.commit_id), &[], &p).unwrap();
    assert_eq!(r.remote_branch("work"), Some(next.commit_id));
}

#[test]
fn a_commit_a_teammate_puts_on_the_branch_during_the_push_of_the_same_one_is_theirs() {
    let r = Remote::new();
    let p = prov("a");
    let (_, change) = change_to_push(&r);
    r.env.store.push("origin", &r.url(), "preview", &Rev::Commit(&change.commit_id), &[], &p).unwrap();
    let action = ["push", "origin", &r.url(), "work", &change.commit_id];
    let mut push = Other::paused(&r.env, "other", &r.env.wc_path("other"), &action, "push.intended", None);
    r.teammate.git(&["fetch", "--quiet", "origin"]);
    r.teammate.git(&["push", "--quiet", "origin", "origin/preview:refs/heads/work"]);
    push.go_on();
    let (status, said) = push.end();
    assert!(status.success(), "it is there: {said}");
    let store = r.env.reopen();
    let err = store.describe("w", "work v2", &p).unwrap_err();
    assert!(matches!(err, loom_vcs_core::Error::Immutable(_)), "on a branch someone else put it on: {err}");
    assert_eq!(r.remote_branch("work"), Some(change.commit_id));
}

#[test]
fn what_a_teammate_pushes_during_a_push_is_never_overwritten() {
    for new_branch in [true, false] {
        let r = Remote::new();
        let p = prov("a");
        let (_, mut change) = change_to_push(&r);
        if !new_branch {
            r.env.store.push("origin", &r.url(), "work", &Rev::Commit(&change.commit_id), &[], &p).unwrap();
            change = r.env.store.describe("w", "work v2", &p).unwrap();
        }
        let action = ["push", "origin", &r.url(), "work", &change.commit_id];
        let mut push = Other::paused(&r.env, "other", &r.env.wc_path("other"), &action, "push.intended", None);
        let theirs = r.teammate.commit(&[("t.txt", "t\n")], "theirs");
        r.teammate.git(&["push", "--quiet", "--force", "origin", "main:work"]);
        push.go_on();
        let (status, said) = push.end();
        assert!(!status.success() && said.contains("moved on origin"), "{said}");
        assert_eq!(r.remote_branch("work"), Some(theirs), "new branch {new_branch}");
    }
}

#[test]
fn a_teammates_commit_stays_protected_when_the_push_on_top_of_it_is_cut() {
    each(UNFLUSHED, |&&left| {
        let r = Remote::new();
        let p = prov("a");
        let (_, change) = change_to_push(&r);
        r.env.store.push("origin", &r.url(), "work", &Rev::Commit(&change.commit_id), &[], &p).unwrap();
        r.teammate.git(&["fetch", "--quiet", "origin"]);
        r.teammate.git(&["checkout", "--quiet", "-b", "work", "origin/work"]);
        let theirs = r.teammate.commit(&[("t.txt", "t\n")], "fixup");
        r.teammate.git(&["push", "--quiet", "origin", "work"]);
        r.env.store.fetch("origin", &r.url(), &p).unwrap();
        let write = |parent: &str, text: &str| {
            let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(text.as_bytes()))];
            r.env.store.write_change(&Rev::Commit(parent), files, text, &p).unwrap().commit_id
        };
        let (on_top, dropping) = (write(&theirs, "on top"), write(&change.commit_id, "dropping theirs"));
        push_killed(&r, "push.sent", Cut::Power(left), &on_top);

        let store = r.env.reopen();
        let err = store.push("origin", &r.url(), "work", &Rev::Commit(&dropping), &[], &p).unwrap_err().to_string();
        assert!(err.contains(&theirs), "{err}");
        assert_eq!(r.remote_branch("work").as_deref(), Some(on_top.as_str()));
    });
}

#[test]
fn a_fetch_redone_after_a_kill_keeps_every_object_once_it_publishes() {
    each(cuts_at(&["fetch.transferred", "fetch.named"]), |(point, left)| {
        let r = Remote::new();
        let tip = r.teammate.commit(&[("b.txt", "b\n")], "second");
        r.teammate.git(&["push", "--quiet", "origin", "main"]);
        let url = r.url();
        let fetch: &[&str] = &["fetch", "origin", &url];
        crash_children(&r.env, &r.env.wc_path("w"), *left, &[(point, fetch), ("tx.publish.after", fetch)]);
        let store = r.env.reopen();
        assert_eq!(store.read_file(&Rev::Commit(&tip), "b.txt").unwrap().unwrap(), b"b\n");
        assert_consistent(&store, "fetch redone");
    });
}

#[test]
fn a_push_that_lands_after_its_process_died_is_still_recognised() {
    // git outlives a killed parent: the push it was running may reach the remote after a fetch saw the old head.
    let r = Remote::new();
    let p = prov("a");
    let (_, change) = change_to_push(&r);
    r.env.store.push("origin", &r.url(), "work", &Rev::Commit(&change.commit_id), &[], &p).unwrap();
    let late = r.env.store.describe("w", "work v2", &p).unwrap();
    push_killed(&r, "push.intended", Cut::Kill, &late.commit_id);
    let store = r.env.reopen();
    store.fetch("origin", &r.url(), &p).unwrap();
    let refspec = format!("+{}:refs/heads/work", late.commit_id);
    let mut git = std::process::Command::new("git");
    git.arg("--git-dir").arg(store.git_dir()).args(["push", "--quiet", &r.url(), &refspec]);
    assert!(git.status().unwrap().success());

    let next = store.describe("w", "work v3", &p).unwrap();
    store.push("origin", &r.url(), "work", &Rev::Commit(&next.commit_id), &[], &p).unwrap();
    assert_eq!(r.remote_branch("work").as_deref(), Some(next.commit_id.as_str()));
}

#[test]
fn a_teammates_commit_this_store_once_meant_to_push_is_never_dropped() {
    for fetch_between in [false, true] {
        let r = Remote::new();
        let p = prov("a");
        let (_, change) = change_to_push(&r);
        let push = |store: &Repo, id: &str| store.push("origin", &r.url(), "work", &Rev::Commit(id), &[], &p);
        push(&r.env.store, &change.commit_id).unwrap();
        r.teammate.git(&["fetch", "--quiet", "origin"]);
        r.teammate.git(&["checkout", "--quiet", "-b", "theirs", "origin/work"]);
        let theirs = r.teammate.commit(&[("t.txt", "t\n")], "theirs");
        r.teammate.git(&["push", "--quiet", "origin", "theirs"]);
        r.env.store.fetch("origin", &r.url(), &p).unwrap();
        push_killed(&r, "push.intended", Cut::Kill, &theirs);
        r.teammate.git(&["push", "--quiet", "origin", "theirs:work"]);

        let store = r.env.reopen();
        if fetch_between {
            store.fetch("origin", &r.url(), &p).unwrap();
        }
        // The first one finds out how the killed push ended; the second goes by what the first made of it.
        let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(b"2\n"))];
        for text in ["beside theirs", "beside theirs, again"] {
            let beside = store.write_change(&Rev::Commit(&change.commit_id), files, text, &p).unwrap().commit_id;
            let pushed = push(&store, &beside);
            assert!(pushed.is_err(), "{pushed:?}");
            assert_eq!(r.remote_branch("work").as_deref(), Some(theirs.as_str()), "fetch between: {fetch_between}");
        }
    }
}

#[test]
fn a_branch_a_teammate_continued_after_a_killed_push_takes_a_commit_on_top() {
    let r = Remote::new();
    let p = prov("a");
    let (_, change) = change_to_push(&r);
    push_killed(&r, "push.sent", Cut::Kill, &change.commit_id);
    r.teammate.git(&["fetch", "--quiet", "origin"]);
    r.teammate.git(&["checkout", "--quiet", "-b", "work", "origin/work"]);
    let theirs = r.teammate.commit(&[("t.txt", "t\n")], "theirs");
    r.teammate.git(&["push", "--quiet", "origin", "work"]);

    let store = r.env.reopen();
    store.fetch("origin", &r.url(), &p).unwrap();
    let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(b"2\n"))];
    let on_top = store.write_change(&Rev::Commit(&theirs), files, "on top", &p).unwrap().commit_id;
    let pushed = store.push("origin", &r.url(), "work", &Rev::Commit(&on_top), &[], &p).unwrap();
    assert_eq!(pushed.replaced.as_deref(), Some(theirs.as_str()));
    assert_eq!(r.remote_branch("work").as_deref(), Some(on_top.as_str()));
}
