//! Crash safety: a real child process is killed at each kill point while it saves or updates a working copy, then
//! the store is reopened. Nothing that was saved or typed is lost, the operation log stays readable, and divergent
//! operation heads left by the crash are merged on the next load.

#![cfg(feature = "test-fault")]

mod common;

use std::path::Path;
use std::process::Command;

use common::{Env, file, prov};
use loom_vcs_core::engine::{BackendKind, ChangeInfo, Rev};
use loom_vcs_core::fault::KILLED_AT;
use loom_vcs_fixtures::write;

/// Kill points on the snapshot path, in the order a snapshot passes them.
const SNAPSHOT_POINTS: &[&str] = &[
    "wc.snapshot.after",
    "tx.write.before",
    "tx.publish.before",
    "op_heads.add.before",
    "op_heads.remove_old.before",
    "op_heads.remove_old.after",
    "tx.publish.after",
    "wc.finish.before",
];

/// Kill points while a moved change's files are written into the working copy.
const CHECKOUT_POINTS: &[&str] = &["wc.check_out.before", "wc.check_out.after"];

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

/// Runs the child and asserts it died at the kill point (a child that finishes means the point was never reached).
fn crash_child(kind: BackendKind, store: &Path, wc: &Path, point: &str, action: &[&str]) {
    let name = wc.file_name().unwrap().to_str().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
        .args([kind_arg(kind), &store.display().to_string(), name, &wc.display().to_string()])
        .args(action)
        .env("LOOM_VCS_KILL_AT", point)
        .output()
        .expect("running the crash child");
    assert!(
        killed_at(&out, point),
        "child was not killed at {point}: {:?} {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn snapshot_crash(kind: BackendKind, point: &str) {
    let env = Env::new(kind);
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &prov("a")).unwrap();
    write(&wc, "a.txt", "0\n");
    env.store.snapshot("w", &wc, &prov("a")).unwrap();

    crash_child(kind, env.store.root(), &wc, point, &["write-snapshot", "a.txt", "1\n"]);

    let store = env.reopen();
    assert!(store.op_heads().unwrap().len() <= 2, "{point}");
    store.oplog(1000).unwrap();
    store.snapshot("w", &wc, &prov("a")).unwrap();
    assert_eq!(store.op_heads().unwrap().len(), 1, "{point}: heads merged");
    assert_eq!(file(&wc, "a.txt").unwrap(), "1\n", "{point}: file on disk");
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"1\n", "{point}: saved");
    assert_eq!(store.snapshot("w", &wc, &prov("a")).unwrap().op_id, None, "{point}: settled");
}

fn checkout_crash(kind: BackendKind, point: &str) {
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

    crash_child(kind, env.store.root(), &wc, point, &["snapshot"]);

    let store = env.reopen();
    store.snapshot("w", &wc, &p).unwrap();
    for (path, want) in [("t.txt", "t1\n"), ("mine.txt", "saved\n"), ("unsaved.txt", "typed\n")] {
        assert_eq!(file(&wc, path).as_deref(), Some(want), "{point}: {path} on disk");
        assert_eq!(
            store.read_file(&Rev::WorkingCopy("w"), path).unwrap().as_deref(),
            Some(want.as_bytes()),
            "{point}: {path} saved"
        );
    }
    assert_eq!(store.op_heads().unwrap().len(), 1);
}

both_backends!(a_crash_at_any_point_of_a_snapshot_loses_nothing, |kind| {
    for point in SNAPSHOT_POINTS {
        snapshot_crash(kind, point);
    }
});

both_backends!(a_crash_while_files_are_updated_loses_nothing, |kind| {
    for point in CHECKOUT_POINTS {
        checkout_crash(kind, point);
    }
});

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

    crash_child(BackendKind::Git, env.store.root(), &wc, "wc.add.published", &["add"]);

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

/// A store with two changes that hold files, for working copies made on or editing one of them.
fn store_with_two_changes() -> (Env, [ChangeInfo; 2]) {
    let env = Env::new(BackendKind::Git);
    let root = env.store.root_commit_id();
    let change = |text: &str| {
        let files = [("a.txt", Some(text.as_bytes())), ("dir/b.txt", Some(text.as_bytes()))];
        env.store.write_change(&Rev::Commit(&root), &files, text, &prov("a")).unwrap()
    };
    let changes = [change("x\n"), change("y\n")];
    (env, changes)
}

#[test]
fn a_half_made_working_copy_is_never_saved_and_is_finished_by_making_it_again() {
    for action in ["add", "edit"] {
        let (env, [x, _]) = store_with_two_changes();
        let wc = env.wc_path("w");
        let on_x = Rev::Commit(&x.commit_id);

        crash_child(BackendKind::Git, env.store.root(), &wc, "wc.check_out.before", &[action, &x.commit_id]);

        // Nothing was checked out yet: saving the directory now would record every file of the change as deleted.
        let store = env.reopen();
        let registered = store.show(&Rev::WorkingCopy("w")).unwrap();
        let err = store.snapshot("w", &wc, &prov("a")).unwrap_err().to_string();
        assert!(err.contains("not finished"), "{action}: {err}");
        assert_eq!(store.show(&Rev::WorkingCopy("w")).unwrap(), registered, "{action}: the change is untouched");
        let resumed = match action {
            "add" => store.add_working_copy("w", &wc, Some(&on_x), &prov("a")).unwrap(),
            _ => store.edit_working_copy("w", &wc, &on_x, &prov("a")).unwrap(),
        };
        assert_eq!(resumed, registered, "{action}");
        assert_eq!(file(&wc, "a.txt").as_deref(), Some("x\n"), "{action}");
        assert_eq!(file(&wc, "dir/b.txt").as_deref(), Some("x\n"), "{action}");
        assert_eq!(store.snapshot("w", &wc, &prov("a")).unwrap().op_id, None, "{action}: nothing to save");
    }
}

#[test]
fn an_interrupted_working_copy_is_resumed_only_by_the_request_that_started_it() {
    let (env, [x, y]) = store_with_two_changes();
    let wc = env.wc_path("w");
    let p = prov("a");
    let (on_x, on_y) = (Rev::Commit(&x.commit_id), Rev::Commit(&y.commit_id));

    crash_child(BackendKind::Git, env.store.root(), &wc, "wc.add.published", &["add", &x.commit_id]);

    let store = env.reopen();
    let registered = store.show(&Rev::WorkingCopy("w")).unwrap();
    for other in [
        store.add_working_copy("w", &wc, Some(&on_y), &p),
        store.edit_working_copy("w", &wc, &on_y, &p),
        store.edit_working_copy("w", &wc, &on_x, &p),
    ] {
        let err = other.expect_err("another request").to_string();
        assert!(err.contains("not finished") && err.contains(&x.commit_id), "{err}");
    }
    assert_eq!(store.add_working_copy("w", &wc, Some(&on_x), &p).unwrap(), registered);
    drop(store);

    // An interrupted edit is not answered with a new change on the same parent either.
    let wc = env.wc_path("w2");
    let store = env.reopen();
    let empty = store.write_change(&on_x, &[], "", &p).unwrap();
    crash_child(BackendKind::Git, env.store.root(), &wc, "wc.add.published", &["edit", &empty.commit_id]);
    let store = env.reopen();
    assert!(store.add_working_copy("w2", &wc, Some(&on_x), &p).is_err());
    // The change was rewritten since; the same request still finds it.
    store.describe("w2", "described meanwhile", &p).unwrap();
    let resumed = store.edit_working_copy("w2", &wc, &Rev::Change(&empty.change_id), &p).unwrap();
    assert_eq!((resumed.change_id, resumed.description.as_str()), (empty.change_id, "described meanwhile"));
}

#[test]
fn a_working_copy_whose_directory_binding_was_cut_short_can_still_be_made() {
    // Killed while the binding is written: there is no binding yet, never half of one.
    let env = Env::new(BackendKind::Git);
    let wc = env.wc_path("w");
    crash_child(BackendKind::Git, env.store.root(), &wc, "write_atomic.rename.before", &["add"]);
    let binding = env.store.root().join("wc/w/loom-wc-path");
    assert!(!binding.exists());
    env.reopen().add_working_copy("w", &wc, None, &prov("a")).unwrap();

    // A binding a file system emptied names no directory; it does not block the name for good.
    let (env, [x, _]) = store_with_two_changes();
    let wc = env.wc_path("w");
    crash_child(BackendKind::Git, env.store.root(), &wc, "wc.add.published", &["add", &x.commit_id]);
    std::fs::write(env.store.root().join("wc/w/loom-wc-path"), "").unwrap();
    let store = env.reopen();
    store.add_working_copy("w", &wc, Some(&Rev::Commit(&x.commit_id)), &prov("a")).unwrap();
    assert_eq!(store.snapshot("w", &wc, &prov("a")).unwrap().op_id, None);
    let elsewhere = env.wc_path("elsewhere");
    assert!(store.snapshot("w", &elsewhere, &prov("a")).is_err(), "bound to its own directory again");
}

#[test]
fn a_name_that_differs_only_in_case_never_takes_over_an_interrupted_working_copy() {
    let env = Env::new(BackendKind::Git);
    let wc = env.wc_path("w");

    crash_child(BackendKind::Git, env.store.root(), &wc, "wc.add.published", &["add"]);

    let store = env.reopen();
    let registered = store.show(&Rev::WorkingCopy("w")).unwrap();
    let err = store.add_working_copy("W", &wc, None, &prov("a")).unwrap_err().to_string();
    assert!(err.contains("only in case"), "{err}");
    assert!(store.show(&Rev::WorkingCopy("W")).is_err(), "nothing was registered");
    assert_eq!(store.add_working_copy("w", &wc, None, &prov("a")).unwrap(), registered);
    write(&wc, "a.txt", "1\n");
    store.snapshot("w", &wc, &prov("a")).unwrap();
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
