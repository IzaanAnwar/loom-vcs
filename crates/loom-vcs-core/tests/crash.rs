//! Crash safety: a real child process is killed at each kill point while it saves, updates, rebases, imports or folds,
//! then the store is reopened. Nothing that was saved or typed is lost, the operation log stays readable, divergent
//! operation heads left by the crash are merged on the next load, and the store passes a full consistency check.
//!
//! Each kill point also runs as a power cut: after the kill, every write the store had not made durable is undone,
//! following the store's own flush journal. A file the child created or changed survives only if it was flushed and
//! its directory was flushed, both before a barrier, and every directory it created survives only if its entry in
//! its parent was flushed the same way. A file it removed stays removed, flushed or not: the worst case for anything
//! that relied on it. Everything else returns to how it was before the child ran.

#![cfg(feature = "test-fault")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Env, file, prov};
use loom_vcs_core::engine::{BackendKind, ChangeInfo, FsckDepth, Repo, Rev};
use loom_vcs_core::fault::KILLED_AT;
use loom_vcs_fixtures::write;

/// Kill points on the snapshot path, in the order a snapshot passes them.
const SNAPSHOT_POINTS: &[&str] = &[
    "wc.snapshot.after",
    "tx.write.before",
    "tx.publish.before",
    "op_heads.flush.before",
    "op_heads.add.before",
    "op_heads.remove_old.before",
    "op_heads.remove_old.after",
    "tx.publish.after",
    "wc.finish.before",
];

/// Kill points while a moved change's files are written into the working copy.
const CHECKOUT_POINTS: &[&str] = &["wc.check_out.before", "wc.check_out.after"];

/// Kill points of a transaction that touches no working copy (a rebase).
const TRANSACTION_POINTS: &[&str] = &[
    "tx.write.before",
    "tx.publish.before",
    "op_heads.flush.before",
    "op_heads.add.before",
    "op_heads.remove_old.before",
    "op_heads.remove_old.after",
    "tx.publish.after",
];

const FOLD_POINTS: &[&str] = &["fold.objects.after", "fold.chain.after", "fold.done"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// The process dies; what it wrote stays on disk.
    Kill,
    /// The machine loses power; only what the store made durable stays.
    Power,
}

const CUTS: &[Cut] = &[Cut::Kill, Cut::Power];

fn kind_arg(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Git => "git",
        #[cfg(feature = "native-store")]
        BackendKind::Native => "native",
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

/// Every file under a directory, with its bytes, and every directory (the top one as the empty path).
#[derive(Clone, Default)]
struct Tree {
    files: BTreeMap<PathBuf, Vec<u8>>,
    dirs: BTreeSet<PathBuf>,
}

fn tree_under(root: &Path) -> Tree {
    fn walk(root: &Path, dir: &Path, out: &mut Tree) {
        out.dirs.insert(dir.strip_prefix(root).unwrap().to_path_buf());
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(root, &path, out);
            } else if kind.is_file() {
                out.files.insert(path.strip_prefix(root).unwrap().to_path_buf(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = Tree::default();
    walk(root, root, &mut out);
    out
}

/// Undoes every write to `root` the flush journal does not show as durable, taking the worst case wherever it does
/// not: an unflushed creation or change is lost, an unflushed removal sticks.
fn power_cut(root: &Path, before: &Tree, journal: &Path) {
    let rel = |p: &str| Path::new(p).strip_prefix(root).map(Path::to_path_buf).ok();
    let (mut files, mut dirs) = (BTreeSet::new(), BTreeSet::new());
    let (mut queued_files, mut queued_dirs) = (BTreeSet::new(), BTreeSet::new());
    for line in std::fs::read_to_string(journal).unwrap_or_default().lines() {
        let (tag, path) = line.split_once('\t').unwrap();
        match tag {
            "file" => queued_files.extend(rel(path)),
            "dir" => queued_dirs.extend(rel(path)),
            "barrier" => {
                files.append(&mut queued_files);
                dirs.append(&mut queued_dirs);
            }
            other => panic!("unknown journal entry {other}"),
        }
    }
    let parent = |p: &Path| p.parent().map(Path::to_path_buf).unwrap_or_default();
    // A directory created since `before` exists after the cut only if its entry in its parent was flushed and that
    // parent exists too.
    let survives = |dir: &Path| {
        let mut d = dir.to_path_buf();
        while !before.dirs.contains(&d) {
            if d.as_os_str().is_empty() || !dirs.contains(&parent(&d)) {
                return false;
            }
            d = parent(&d);
        }
        true
    };
    let after = tree_under(root);
    for (path, bytes) in &after.files {
        if before.files.get(path) == Some(bytes) {
            continue;
        }
        if files.contains(path) && dirs.contains(&parent(path)) && survives(&parent(path)) {
            continue;
        }
        match before.files.get(path) {
            Some(old) => std::fs::write(root.join(path), old).unwrap(),
            None => std::fs::remove_file(root.join(path)).unwrap(),
        }
    }
    for dir in after.dirs.iter().rev() {
        if !survives(dir) && root.join(dir).exists() {
            std::fs::remove_dir_all(root.join(dir)).unwrap();
        }
    }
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

/// The child killed at `point`; for a power cut, then everything under `cut_root` it had not made durable undone.
fn crash_child_in(cut_root: &Path, kind: BackendKind, store: &Path, wc: &Path, point: &str, cut: Cut, action: &[&str]) {
    let before = tree_under(cut_root);
    let journal = cut_root.with_extension("flush-journal");
    let _ = std::fs::remove_file(&journal);
    run_killed(kind, store, wc, point, action, &journal);
    if cut == Cut::Power {
        power_cut(cut_root, &before, &journal);
    }
}

fn crash_child(kind: BackendKind, store: &Path, wc: &Path, point: &str, cut: Cut, action: &[&str]) {
    crash_child_in(store, kind, store, wc, point, cut, action);
}

/// Children that run one after another on the same store, each killed at its point, then a power cut that undoes
/// whatever none of them made durable. A process finds what earlier ones left only in memory on disk like anything
/// else, so this is how trusting a file merely because it exists shows up.
fn crash_children(env: &Env, wc: &Path, runs: &[(&str, &[&str])]) {
    let root = env.store.root();
    let before = tree_under(root);
    let journal = root.with_extension("flush-journal");
    let _ = std::fs::remove_file(&journal);
    for (point, action) in runs {
        run_killed(BackendKind::Git, root, wc, point, action, &journal);
    }
    power_cut(root, &before, &journal);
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
    assert!(heads.len() <= 2, "{what}");
    store.oplog(1000).unwrap();
    store.snapshot("w", &wc, &prov("a")).unwrap();
    assert_eq!(store.op_heads().unwrap().len(), 1, "{what}: heads merged");
    assert_eq!(file(&wc, "a.txt").unwrap(), "1\n", "{what}: file on disk");
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"1\n", "{what}: saved");
    assert_eq!(store.snapshot("w", &wc, &prov("a")).unwrap().op_id, None, "{what}: settled");
    if kind == BackendKind::Git {
        assert_consistent(&store, &what);
    }
}

fn checkout_crash(kind: BackendKind, point: &str, cut: Cut) {
    let env = Env::new(kind);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let base = env.store.write_change(&Rev::Commit(&root), &[("t.txt", Some(b"t0\n"))], "trunk", &p).unwrap();
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&base.commit_id)), &p).unwrap();
    write(&wc, "mine.txt", "saved\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let trunk =
        env.store.write_change(&Rev::Commit(&base.commit_id), &[("t.txt", Some(b"t1\n"))], "moves", &p).unwrap();
    env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&trunk.commit_id), &p).unwrap();
    write(&wc, "unsaved.txt", "typed\n");

    crash_child(kind, env.store.root(), &wc, point, cut, &["update"]);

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
    assert_eq!(store.op_heads().unwrap().len(), 1, "{what}");
    if kind == BackendKind::Git {
        assert_consistent(&store, &what);
    }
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

both_backends!(a_crash_at_any_point_of_a_snapshot_loses_nothing, |kind| {
    for point in SNAPSHOT_POINTS {
        for cut in CUTS {
            // The frozen native store keeps its own durability; only process kills apply to it.
            if *cut == Cut::Power && kind != BackendKind::Git {
                continue;
            }
            snapshot_crash(kind, point, *cut);
        }
    }
});

both_backends!(a_crash_while_files_are_updated_loses_nothing, |kind| {
    for point in CHECKOUT_POINTS {
        for cut in CUTS {
            if *cut == Cut::Power && kind != BackendKind::Git {
                continue;
            }
            checkout_crash(kind, point, *cut);
        }
    }
});

#[test]
fn a_crash_at_any_point_of_a_rebase_leaves_a_consistent_store() {
    for point in TRANSACTION_POINTS {
        for cut in CUTS {
            rebase_crash(point, *cut);
        }
    }
}

#[test]
fn a_crash_during_an_import_leaves_a_consistent_store_and_the_import_can_be_redone() {
    // Before the import's operation is published, and after it, when every object it copied must be durable.
    for point in ["import.fetched", "tx.publish.after"] {
        for cut in CUTS {
            import_crash(point, *cut);
        }
    }
}

#[test]
fn a_crash_while_keep_refs_are_folded_keeps_every_commit_reachable() {
    for point in FOLD_POINTS {
        for cut in CUTS {
            fold_crash(point, *cut);
        }
    }
}

#[test]
fn the_power_cut_model_undoes_what_was_not_made_durable() {
    let dir = loom_vcs_fixtures::scratch();
    let root = dir.path().join("s");
    std::fs::create_dir_all(root.join("d")).unwrap();
    std::fs::create_dir_all(root.join("e")).unwrap();
    for name in ["kept", "changed", "removed"] {
        std::fs::write(root.join("d").join(name), "old").unwrap();
    }
    std::fs::write(root.join("e/removed"), "old").unwrap();
    let before = tree_under(&root);
    std::fs::write(root.join("d/kept"), "new").unwrap();
    std::fs::write(root.join("d/changed"), "new").unwrap();
    std::fs::write(root.join("d/fresh"), "new").unwrap();
    std::fs::write(root.join("d/unflushed"), "new").unwrap();
    std::fs::remove_file(root.join("d/removed")).unwrap();
    std::fs::remove_file(root.join("e/removed")).unwrap();
    for new_dir in ["d/n1/n2", "d/m1/m2", "d/k1"] {
        std::fs::create_dir_all(root.join(new_dir)).unwrap();
        std::fs::write(root.join(new_dir).join("f"), "new").unwrap();
    }
    let journal = dir.path().join("journal");
    let d = root.join("d").display().to_string();
    std::fs::write(
        &journal,
        format!(
            "file\t{d}/kept\nfile\t{d}/fresh\ndir\t{d}\n\
             file\t{d}/n1/n2/f\ndir\t{d}/n1/n2\ndir\t{d}/n1\n\
             file\t{d}/m1/m2/f\ndir\t{d}/m1/m2\n\
             file\t{d}/k1/f\ndir\t{d}/k1\n\
             barrier\t{d}\nfile\t{d}/changed\ndir\t{d}\n"
        ),
    )
    .unwrap();
    power_cut(&root, &before, &journal);
    let read = |p: &str| std::fs::read_to_string(root.join(p)).ok();
    assert_eq!(read("d/kept").as_deref(), Some("new"), "flushed before a barrier");
    assert_eq!(read("d/fresh").as_deref(), Some("new"), "flushed before a barrier");
    assert_eq!(read("d/changed").as_deref(), Some("old"), "flushed, but no barrier after");
    assert_eq!(read("d/unflushed"), None, "never flushed");
    assert_eq!(read("d/removed"), None, "a removal sticks once its directory was flushed");
    assert_eq!(read("e/removed"), None, "and in the worst case without that, too");
    assert_eq!(read("d/n1/n2/f").as_deref(), Some("new"), "each new directory's entry was flushed in its parent");
    assert!(root.join("d/m1").exists(), "m1's entry is in d, which was flushed");
    assert!(!root.join("d/m1/m2").exists(), "m2's entry was never flushed in m1");
    assert_eq!(read("d/k1/f").as_deref(), Some("new"), "k1's entry is in d, which was flushed");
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

    crash_child(BackendKind::Git, env.store.root(), &wc, "tx.publish.after", Cut::Power, &["bundle-import", &file]);

    let store = env.reopen();
    assert_consistent(&store, "bundle import");
    assert_eq!(store.read_file(&Rev::Commit(&tip.commit_id), "b.txt").unwrap().unwrap(), b"b\n");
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
    for first in ["import.fetched", "tx.publish.before"] {
        let env = Env::new(BackendKind::Git);
        let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
        source.commit(&[("a.txt", "a\n")], "first");
        let tip = source.commit(&[("b.txt", "b\n")], "second");
        let src = source.path.display().to_string();
        let import: &[&str] = &["import", &src, "refs/heads/main", "t"];

        crash_children(&env, &env.wc_path("w"), &[(first, import), ("tx.publish.after", import)]);

        let store = env.reopen();
        assert_eq!(store.show(&Rev::Bookmark("t")).unwrap().commit_id, tip, "{first}");
        for (path, text) in [("a.txt", b"a\n"), ("b.txt", b"b\n")] {
            assert_eq!(store.read_file(&Rev::Bookmark("t"), path).unwrap().unwrap(), text, "{first}: {path}");
        }
        assert_consistent(&store, first);
    }
}

#[test]
fn a_bundle_import_redone_after_a_kill_keeps_every_object_once_it_publishes() {
    let (_other, change, bundle) = bundle_of(&[("a.txt", "a\n")]);
    let env = Env::new(BackendKind::Git);
    let import: &[&str] = &["bundle-import", &bundle];

    crash_children(&env, &env.wc_path("w"), &[("tx.publish.before", import), ("tx.publish.after", import)]);

    let store = env.reopen();
    assert_eq!(store.read_file(&Rev::Commit(&change.commit_id), "a.txt").unwrap().unwrap(), b"a\n");
    assert_consistent(&store, "bundle import redone");
}

#[test]
fn a_change_whose_content_only_an_unfinished_import_brought_keeps_it_once_it_publishes() {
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
        &[
            ("import.fetched", &["import", &src, "refs/heads/main", "t"]),
            ("tx.publish.after", &["write-snapshot", "a.txt", "shared\n"]),
        ],
    );

    let store = env.reopen();
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"shared\n");
    assert_consistent(&store, "snapshot after a killed import");
}

#[test]
fn an_import_keeps_objects_a_killed_snapshot_had_already_written() {
    // The killed snapshot left the import's blob and tree as loose files nobody flushed; the import finds them in
    // the store and does not copy them.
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
        &[
            ("op_heads.flush.before", &["write-snapshot", "dir/b.txt", "b\n"]),
            ("tx.publish.after", &["import", &src, "refs/heads/main", "t"]),
        ],
    );

    let store = env.reopen();
    assert_eq!(store.show(&Rev::Bookmark("t")).unwrap().commit_id, tip);
    assert_eq!(store.read_file(&Rev::Bookmark("t"), "dir/b.txt").unwrap().unwrap(), b"b\n");
    assert_consistent(&store, "import after a killed snapshot");
}

#[test]
fn a_bundle_import_keeps_commits_a_killed_writer_had_already_written() {
    // The killed writer left the bundle's very commit as loose files nobody flushed, so git fetches nothing.
    let env = Env::new(BackendKind::Git);
    let root = env.store.root();
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &prov("a")).unwrap();
    let before = tree_under(root);
    let journal = root.with_extension("flush-journal");
    run_killed(BackendKind::Git, root, &wc, "op_heads.flush.before", &["write-snapshot", "a.txt", "a\n"], &journal);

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
    let tip = format!("refs/loom/bundle/{written}");
    git(&["update-ref", &tip, &written]);
    git(&["bundle", "create", "--quiet", &bundle, &tip]);
    git(&["update-ref", "-d", &tip]);
    run_killed(BackendKind::Git, root, &wc, "tx.publish.after", &["bundle-import", &bundle], &journal);
    power_cut(root, &before, &journal);

    let store = env.reopen();
    assert_eq!(store.read_file(&Rev::Commit(&written), "a.txt").unwrap().unwrap(), b"a\n");
}

#[test]
fn packing_keeps_a_loose_object_until_its_packed_copy_is_durable() {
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
        &[("tx.publish.before", &["bundle-import", &bundle]), ("maintain.pruned", &["maintain"])],
    );

    let store = env.reopen();
    assert_eq!(store.read_file(&Rev::Commit(&mine.commit_id), "mine.txt").unwrap().unwrap(), b"shared\n");
    assert_consistent(&store, "packing after a killed bundle import");
}

#[test]
fn the_first_keep_ref_and_the_first_archive_ref_survive_a_power_cut() {
    // A new store has no `refs/jj` yet: the child's write creates it, and the first fold creates `refs/loom`.
    let env = Env::new(BackendKind::Git);
    let wc = env.wc_path("w");
    assert!(!env.store.git_dir().join("refs/jj").exists());

    crash_child(BackendKind::Git, env.store.root(), &wc, "tx.publish.after", Cut::Power, &["add"]);
    // Checked before the engine reads anything: jj recreates a keep ref when it next reads the commit, which would
    // hide the loss from a later check while leaving a window with no root.
    let keep = env.store.git_dir().join("refs/jj/keep");
    assert!(keep.read_dir().map(|d| d.count()).unwrap_or(0) > 0, "the published commit's keep ref survived");
    let store = env.reopen();
    let registered = store.show(&Rev::WorkingCopy("w")).unwrap();
    assert_consistent(&store, "first write");
    drop(store);

    assert!(!env.store.git_dir().join("refs/loom").exists());
    crash_child(BackendKind::Git, env.store.root(), &wc, "fold.done", Cut::Power, &["fold"]);
    let store = env.reopen();
    assert_consistent(&store, "first fold");
    assert_eq!(store.show(&Rev::Commit(&registered.commit_id)).unwrap(), registered);
}

#[test]
fn a_fold_after_a_killed_writer_never_archives_objects_that_a_power_cut_loses() {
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
    run_killed(BackendKind::Git, root, &wc, "op_heads.flush.before", &["write-snapshot", "b.txt", "2\n"], &journal);
    run_killed(BackendKind::Git, root, &wc, "fold.done", &["fold"], &journal);
    power_cut(root, &before, &journal);

    let store = env.reopen();
    assert_consistent(&store, "fold after a killed writer");
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"1\n");
}

#[test]
fn a_power_cut_while_loose_objects_are_packed_loses_no_object() {
    for point in ["maintain.packed", "maintain.pruned"] {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let wc = env.wc_path("w");
        env.store.add_working_copy("w", &wc, None, &p).unwrap();
        let mut saved = vec![];
        for i in 0..5 {
            write(&wc, &format!("f{i}.txt"), format!("{i}\n"));
            saved.push(env.store.snapshot("w", &wc, &p).unwrap().change.commit_id);
        }

        crash_child(BackendKind::Git, env.store.root(), &wc, point, Cut::Power, &["maintain"]);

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
    }
}

#[test]
fn a_power_cut_after_a_store_is_made_leaves_a_store_that_opens() {
    let dir = loom_vcs_fixtures::scratch();
    let parent = dir.path().join("p");
    std::fs::create_dir_all(&parent).unwrap();
    // A first use makes the directory stores are kept in along with the store.
    let store = parent.join("data/stores/store");
    let wc = dir.path().join("w");

    crash_child_in(&parent, BackendKind::Git, &store, &wc, "store.init.after", Cut::Power, &["init"]);

    let opened = Repo::open(&store, &common::opts(1)).expect("a store that finished being made opens");
    assert_consistent(&opened, "init");
    let c = opened.write_change(&Rev::Commit(&opened.root_commit_id()), &[("f", Some(b"x"))], "c", &prov("a")).unwrap();
    assert_eq!(opened.read_file(&Rev::Commit(&c.commit_id), "f").unwrap().unwrap(), b"x");
}

#[test]
fn a_working_copy_cut_while_it_is_made_is_whole_once_it_exists() {
    for point in ["tx.publish.before", "tx.publish.after"] {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let files = [("a.txt", Some(&b"x\n"[..])), ("dir/b.txt", Some(&b"x\n"[..]))];
        let x = env.store.write_change(&Rev::Commit(&env.store.root_commit_id()), &files, "x", &p).unwrap();
        let wc = env.wc_path("w");
        std::fs::create_dir_all(&wc).unwrap();
        // The copy's files and its directory's name are under the test's directory, beside the store.
        let root = env.dir.path();
        crash_child_in(root, BackendKind::Git, env.store.root(), &wc, point, Cut::Power, &["add", &x.commit_id]);

        let store = env.reopen();
        if point == "tx.publish.before" {
            assert!(store.show(&Rev::WorkingCopy("w")).is_err(), "not made yet");
            store.add_working_copy("w", &wc, Some(&Rev::Commit(&x.commit_id)), &p).unwrap();
        }
        assert_eq!(file(&wc, "a.txt").as_deref(), Some("x\n"), "{point}");
        assert_eq!(file(&wc, "dir/b.txt").as_deref(), Some("x\n"), "{point}");
        assert_eq!(store.snapshot("w", &wc, &p).unwrap().op_id, None, "{point}: nothing is taken for an edit");
        assert_consistent(&store, point);
    }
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
    let packs = env.store.git_dir().join("objects/pack");
    std::fs::create_dir_all(&packs).unwrap();
    // What a running `git repack` has not renamed yet, and a lock a finishing `git fetch` removes while packs are
    // listed (a link to nothing opens the same way).
    std::fs::write(packs.join(".tmp-1-pack-0.pack"), "").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("gone", packs.join("pack-0.keep")).unwrap();

    let journal = env.dir.path().join("journal");
    run_killed(BackendKind::Git, env.store.root(), &wc, "fold.done", &["fold"], &journal);

    let flushed = std::fs::read_to_string(&journal).unwrap();
    let object = |commit: &str| format!("objects/{}/{}", &commit[..2], &commit[2..]);
    assert!(!flushed.contains(&object(&old)), "already durable");
    assert!(!flushed.contains("/.tmp-"), "not a pack yet");
    let store = env.reopen();
    assert_eq!(store.keep_ref_count().unwrap(), 0);
    store.show(&Rev::Commit(&new)).unwrap();
    assert_consistent(&store, "fold");
}
