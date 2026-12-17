//! Crash safety: a real child process is killed at each kill point while it saves, updates, rebases, imports or folds,
//! then the store is reopened. Nothing that was saved or typed is lost, the operation log stays readable, divergent
//! operation heads left by the crash are merged on the next load, and the store passes a full consistency check.
//!
//! Each kill point also runs as a power cut: after the kill, every write the store had not made durable is undone,
//! following the store's own flush journal. A file the child created or changed survives only if it was flushed and
//! its directory was flushed, both before a barrier; a file it removed stays removed only if its directory was
//! flushed before a barrier. Everything else returns to how it was before the child ran.

#![cfg(feature = "test-fault")]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Env, file, prov};
use loom_vcs_core::engine::{BackendKind, FsckDepth, Repo, Rev};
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

const FOLD_POINTS: &[&str] = &["fold.objects.after", "fold.chain.after"];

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
/// an abort (a signal on Unix, exit code 3 on Windows). A child that failed any other way was not killed there.
fn killed_at(out: &std::process::Output, point: &str) -> bool {
    #[cfg(unix)]
    let aborted = {
        use std::os::unix::process::ExitStatusExt as _;
        // SIGABRT, the same number on every Unix this runs on.
        out.status.signal() == Some(6)
    };
    #[cfg(windows)]
    let aborted = out.status.code() == Some(3);
    let marker = format!("{KILLED_AT}{point}\n");
    aborted && String::from_utf8_lossy(&out.stderr).contains(&marker)
}

/// Every file under `root`, with its bytes.
fn files_under(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(root, &path, out);
            } else if kind.is_file() {
                out.insert(path.strip_prefix(root).unwrap().to_path_buf(), std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Undoes every write to `root` the flush journal does not show as durable.
fn power_cut(root: &Path, before: &BTreeMap<PathBuf, Vec<u8>>, journal: &Path) {
    let rel = |p: &str| Path::new(p).strip_prefix(root).map(Path::to_path_buf).ok();
    let (mut files, mut dirs) = (BTreeSet::new(), BTreeSet::new());
    let (mut queued_files, mut queued_dirs) = (BTreeSet::new(), BTreeSet::new());
    for line in std::fs::read_to_string(journal).unwrap_or_default().lines() {
        let (tag, path) = line.split_once('\t').unwrap();
        match tag {
            "file" => queued_files.extend(rel(path)),
            "dir" => {
                if Path::new(path) == root {
                    queued_dirs.insert(PathBuf::new());
                } else {
                    queued_dirs.extend(rel(path));
                }
            }
            "barrier" => {
                files.append(&mut queued_files);
                dirs.append(&mut queued_dirs);
            }
            other => panic!("unknown journal entry {other}"),
        }
    }
    let parent = |p: &Path| p.parent().map(Path::to_path_buf).unwrap_or_default();
    let after = files_under(root);
    for (path, bytes) in &after {
        if before.get(path) == Some(bytes) {
            continue;
        }
        if files.contains(path) && dirs.contains(&parent(path)) {
            continue;
        }
        match before.get(path) {
            Some(old) => std::fs::write(root.join(path), old).unwrap(),
            None => std::fs::remove_file(root.join(path)).unwrap(),
        }
    }
    for (path, bytes) in before {
        if !after.contains_key(path) && !dirs.contains(&parent(path)) {
            std::fs::create_dir_all(root.join(parent(path))).unwrap();
            std::fs::write(root.join(path), bytes).unwrap();
        }
    }
}

/// Runs the child and asserts it died at the kill point (a child that finishes means the point was never reached);
/// for a power cut, then undoes whatever it had not made durable.
fn crash_child(kind: BackendKind, store: &Path, wc: &Path, point: &str, cut: Cut, action: &[&str]) {
    let before = files_under(store);
    let journal = store.with_extension("flush-journal");
    let _ = std::fs::remove_file(&journal);
    let out = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
        .args([kind_arg(kind), &store.display().to_string(), "w", &wc.display().to_string()])
        .args(action)
        .env("LOOM_VCS_KILL_AT", point)
        .env("LOOM_VCS_FLUSH_LOG", &journal)
        .output()
        .expect("running the crash child");
    assert!(
        killed_at(&out, point),
        "child was not killed at {point}: {:?} {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    if cut == Cut::Power {
        power_cut(store, &before, &journal);
    }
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

    crash_child(kind, env.store.root(), &wc, point, cut, &["snapshot"]);

    let what = format!("{point} {cut:?}");
    let store = env.reopen();
    store.snapshot("w", &wc, &p).unwrap();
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

fn import_crash(cut: Cut) {
    let env = Env::new(BackendKind::Git);
    let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
    source.commit(&[("a.txt", "a\n")], "first");
    let tip = source.commit(&[("b.txt", "b\n")], "second");
    let wc = env.wc_path("w");
    let src = source.path.display().to_string();

    crash_child(
        BackendKind::Git,
        env.store.root(),
        &wc,
        "import.fetched",
        cut,
        &["import", &src, "refs/heads/main", "t"],
    );

    let what = format!("import.fetched {cut:?}");
    let store = env.reopen();
    assert_consistent(&store, &what);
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
    assert!(report.folded >= 1, "{what}: the interrupted fold is finished by the next one");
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
    for cut in CUTS {
        import_crash(*cut);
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
    std::fs::write(root.join("d/kept"), "old").unwrap();
    std::fs::write(root.join("d/changed"), "old").unwrap();
    std::fs::write(root.join("d/removed"), "old").unwrap();
    let before = files_under(&root);
    std::fs::write(root.join("d/kept"), "new").unwrap();
    std::fs::write(root.join("d/changed"), "new").unwrap();
    std::fs::write(root.join("d/fresh"), "new").unwrap();
    std::fs::write(root.join("d/unflushed"), "new").unwrap();
    std::fs::remove_file(root.join("d/removed")).unwrap();
    let journal = dir.path().join("journal");
    let d = root.join("d").display().to_string();
    std::fs::write(
        &journal,
        format!("file\t{d}/kept\nfile\t{d}/fresh\ndir\t{d}\nbarrier\t{d}\nfile\t{d}/changed\ndir\t{d}\n"),
    )
    .unwrap();
    power_cut(&root, &before, &journal);
    assert_eq!(std::fs::read_to_string(root.join("d/kept")).unwrap(), "new", "flushed before a barrier");
    assert_eq!(std::fs::read_to_string(root.join("d/fresh")).unwrap(), "new", "flushed before a barrier");
    assert_eq!(std::fs::read_to_string(root.join("d/changed")).unwrap(), "old", "flushed, but no barrier after");
    assert!(!root.join("d/unflushed").exists(), "never flushed");
    assert!(!root.join("d/removed").exists(), "its directory was flushed before a barrier");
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
fn a_crash_after_a_working_copy_is_registered_is_resumed_by_making_it_again() {
    let env = Env::new(BackendKind::Git);
    let wc = env.wc_path("w");

    crash_child(BackendKind::Git, env.store.root(), &wc, "wc.add.published", Cut::Kill, &["add"]);

    let store = env.reopen();
    let registered = store.show(&Rev::WorkingCopy("w")).unwrap();
    let resumed = store.add_working_copy("w", &wc, None, &prov("a")).unwrap();
    assert_eq!(resumed, registered, "finished with the change it was registered with");
    write(&wc, "a.txt", "1\n");
    store.snapshot("w", &wc, &prov("a")).unwrap();
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"1\n");
    let again = store.add_working_copy("w", &wc, None, &prov("a")).unwrap_err().to_string();
    assert!(again.contains("already exists"), "{again}");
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
