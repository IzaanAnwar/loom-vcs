//! Making and updating working copies while processes die and others run: a copy exists whole or not at all, one name
//! has one directory, and nothing a person or agent typed is replaced before it was saved.

#![cfg(feature = "test-fault")]

mod common;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};

use common::{Env, file, prov};
use loom_vcs_core::engine::{BackendKind, ChangeInfo, Repo, Rev};
use loom_vcs_core::fault::{KILLED_AT, PAUSED_AT};
use loom_vcs_fixtures::write;

/// Every point a process can die at before the operation that registers a new working copy is published.
const BEFORE_IT_EXISTS: &[&str] = &[
    "write_atomic.rename.before",
    "tx.write.before",
    "wc.check_out.before",
    "wc.check_out.after",
    "wc.finish.before",
    "tx.publish.before",
];

/// One engine action in another process.
struct Other {
    child: Child,
    stderr: BufReader<ChildStderr>,
}

impl Other {
    fn run(env: &Env, name: &str, wc: &Path, action: &[&str], faults: &[(&str, &str)]) -> Self {
        Self::run_in(env.store.root(), name, wc, action, faults)
    }

    fn run_in(store: &Path, name: &str, wc: &Path, action: &[&str], faults: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
            .args(["git", &store.display().to_string(), name, &wc.display().to_string()])
            .args(action)
            .envs(faults.iter().copied())
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("running the crash child");
        let stderr = BufReader::new(child.stderr.take().unwrap());
        Self { child, stderr }
    }

    /// Starts an action and returns once it waits at `point`.
    fn paused(env: &Env, name: &str, wc: &Path, action: &[&str], point: &str, kill_at: Option<&str>) -> Self {
        Self::paused_in(env.store.root(), name, wc, action, point, kill_at)
    }

    fn paused_in(store: &Path, name: &str, wc: &Path, action: &[&str], point: &str, kill_at: Option<&str>) -> Self {
        let mut faults = vec![("LOOM_VCS_PAUSE_AT", point)];
        faults.extend(kill_at.map(|at| ("LOOM_VCS_KILL_AT", at)));
        let mut other = Self::run_in(store, name, wc, action, &faults);
        let mut line = String::new();
        other.stderr.read_line(&mut line).unwrap();
        assert_eq!(line, format!("{PAUSED_AT}{point}\n"));
        other
    }

    fn go_on(&mut self) {
        let _ = self.child.stdin.take().unwrap().write_all(b"\n");
    }

    fn end(mut self) -> (ExitStatus, String) {
        let mut said = String::new();
        self.stderr.read_to_string(&mut said).unwrap();
        (self.child.wait().unwrap(), said)
    }

    /// Gives a process that may have to wait for another one time to finish first.
    fn settle(&mut self) {
        for _ in 0..40 {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

fn kill(env: &Env, name: &str, wc: &Path, action: &[&str], point: &str) {
    let (status, said) = Other::run(env, name, wc, action, &[("LOOM_VCS_KILL_AT", point)]).end();
    assert!(!status.success() && said.contains(&format!("{KILLED_AT}{point}\n")), "{point}: {status:?} {said}");
}

/// A store with two changes that hold different text in the same files.
fn two_changes() -> (Env, [ChangeInfo; 2]) {
    let env = Env::new(BackendKind::Git);
    let root = env.store.root_commit_id();
    let change = |text: &str| {
        let files = [("a.txt", Some(text.as_bytes())), ("dir/b.txt", Some(text.as_bytes()))];
        env.store.write_change(&Rev::Commit(&root), &files, text, &prov("a")).unwrap()
    };
    let changes = [change("x\n"), change("y\n")];
    (env, changes)
}

fn assert_whole(env: &Env, name: &str, wc: &Path, text: &str, why: &str) {
    for path in ["a.txt", "dir/b.txt"] {
        assert_eq!(file(wc, path).as_deref(), Some(text), "{why}: {path} on disk");
    }
    assert_eq!(env.store.snapshot(name, wc, &prov("a")).unwrap().op_id, None, "{why}: nothing to save");
}

/// Every file under `dir`, by path relative to it.
fn files_under(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap()) {
            if entry.file_type().unwrap().is_dir() {
                walk(root, &entry.path(), out);
            } else {
                out.push(entry.path().strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = vec![];
    walk(dir, dir, &mut out);
    out
}

#[test]
fn a_copy_whose_making_was_cut_short_does_not_exist() {
    for point in BEFORE_IT_EXISTS {
        for action in ["add", "edit"] {
            let (env, [x, _]) = two_changes();
            let wc = env.wc_path("w");
            let before = env.store.visible_heads().unwrap();
            kill(&env, "w", &wc, &[action, &x.commit_id], point);

            let store = env.reopen();
            let why = format!("{action} killed at {point}");
            assert!(store.show(&Rev::WorkingCopy("w")).is_err(), "{why}: found by a lookup");
            assert!(store.describe("w", "mine", &prov("a")).is_err(), "{why}: described");
            assert!(store.new_change("w", &prov("a")).is_err(), "{why}: given a new change");
            assert!(store.snapshot("w", &wc, &prov("a")).is_err(), "{why}: snapshotted");
            assert_eq!(store.visible_heads().unwrap(), before, "{why}: history changed");
        }
    }
}

#[test]
fn any_request_after_a_cut_short_one_starts_fresh() {
    for point in BEFORE_IT_EXISTS {
        for (name, dir) in [("w", "w"), ("W", "w"), ("other", "w"), ("w", "elsewhere")] {
            let (env, [x, y]) = two_changes();
            let wc = env.wc_path("w");
            kill(&env, "w", &wc, &["add", &x.commit_id], point);

            let store = env.reopen();
            let why = format!("{name} at {dir} after a kill at {point}");
            let wc = env.wc_path(dir);
            let made = store
                .add_working_copy(name, &wc, Some(&Rev::Commit(&y.commit_id)), &prov("a"))
                .unwrap_or_else(|e| panic!("{why}: {e}"));
            assert_eq!(made.parent_commit_ids, vec![y.commit_id.clone()], "{why}");
            assert_whole(&env, name, &wc, "y\n", &why);
            if name != "w" {
                assert!(store.show(&Rev::WorkingCopy("w")).is_err(), "{why}: the first request came back");
            }
        }
    }
}

#[test]
fn a_copy_exists_whole_once_its_operation_is_published() {
    for action in ["add", "edit"] {
        let (env, [x, _]) = two_changes();
        let wc = env.wc_path("w");
        kill(&env, "w", &wc, &[action, &x.commit_id], "tx.publish.after");
        assert_whole(&env, "w", &wc, "x\n", action);
        let again = env.reopen().add_working_copy("w", &wc, None, &prov("a")).unwrap_err().to_string();
        assert!(again.contains("already exists"), "{again}");
    }
}

#[test]
fn files_of_an_interrupted_copy_are_set_aside_never_deleted() {
    let (env, [x, y]) = two_changes();
    let wc = env.wc_path("w");
    kill(&env, "w", &wc, &["add", &x.commit_id], "tx.publish.before");
    write(&wc, "typed.txt", "meanwhile\n");
    env.reopen().add_working_copy("w", &wc, Some(&Rev::Commit(&y.commit_id)), &prov("a")).unwrap();
    assert_whole(&env, "w", &wc, "y\n", "made again");
    assert_eq!(file(&wc, "typed.txt"), None);
    let kept = files_under(wc.parent().unwrap());
    for name in ["a.txt", "typed.txt"] {
        assert!(kept.iter().any(|p| !p.starts_with("w/") && p.ends_with(name)), "{name} is gone: {kept:?}");
    }
}

#[test]
fn a_copy_made_elsewhere_leaves_the_directory_of_an_interrupted_one_alone() {
    let (env, [x, y]) = two_changes();
    let wc = env.wc_path("w");
    kill(&env, "w", &wc, &["add", &x.commit_id], "tx.publish.before");
    std::fs::remove_dir_all(&wc).unwrap();
    write(&wc, "project.txt", "somebody's\n");
    let elsewhere = env.wc_path("elsewhere");
    env.store.add_working_copy("w", &elsewhere, Some(&Rev::Commit(&y.commit_id)), &prov("a")).unwrap();
    assert_whole(&env, "w", &elsewhere, "y\n", "made elsewhere");
    assert_eq!(files_under(&wc), vec!["project.txt"]);
}

#[test]
fn a_copy_asked_for_in_a_directory_with_files_is_refused_whatever_was_interrupted_before() {
    let (env, [x, _]) = two_changes();
    kill(&env, "w", &env.wc_path("w"), &["add", &x.commit_id], "tx.publish.before");
    let elsewhere = env.wc_path("elsewhere");
    write(&elsewhere, "project.txt", "somebody's\n");
    let made = env.store.add_working_copy("w", &elsewhere, Some(&Rev::Commit(&x.commit_id)), &prov("a"));
    assert!(made.unwrap_err().to_string().contains("made in an empty directory"));
    assert_eq!(files_under(&elsewhere), vec!["project.txt"]);
}

#[test]
fn a_directory_with_files_in_it_is_never_taken_for_a_new_copy() {
    let (env, [x, _]) = two_changes();
    let wc = env.wc_path("w");
    // Interrupted before anything of it was in the directory: what is there since is the person's.
    kill(&env, "w", &wc, &["add", &x.commit_id], "wc.check_out.before");
    write(&wc, "a.txt", "mine\n");
    let on_x = Rev::Commit(&x.commit_id);
    let err = env.reopen().add_working_copy("w", &wc, Some(&on_x), &prov("a")).unwrap_err().to_string();
    assert!(err.contains("made in an empty directory"), "{err}");
    assert_eq!(file(&wc, "a.txt").as_deref(), Some("mine\n"));
}

#[test]
fn one_directory_has_one_name() {
    let (env, [x, y]) = two_changes();
    let wc = env.wc_path("w");
    let (on_x, on_y) = (Rev::Commit(&x.commit_id), Rev::Commit(&y.commit_id));
    env.store.add_working_copy("w", &wc, Some(&on_x), &prov("a")).unwrap();
    for path in ["a.txt", "dir/b.txt"] {
        std::fs::remove_file(wc.join(path)).unwrap();
    }
    std::fs::remove_dir(wc.join("dir")).unwrap();
    let err = env.store.add_working_copy("other", &wc, Some(&on_y), &prov("a")).expect_err("taken").to_string();
    assert!(err.contains("working copy w"), "{err}");
    assert!(env.store.show(&Rev::WorkingCopy("other")).is_err());
}

#[test]
fn an_undone_copy_is_not_taken_for_an_interrupted_one() {
    let (env, [x, _]) = two_changes();
    let wc = env.wc_path("w");
    let on_x = Rev::Commit(&x.commit_id);
    env.store.add_working_copy("w", &wc, Some(&on_x), &prov("a")).unwrap();
    let made = env.store.oplog(1).unwrap().remove(0).id;
    write(&wc, "typed.txt", "unsaved\n");
    env.store.undo(&made, &prov("a")).unwrap();
    for (name, dir) in [("w", "fresh"), ("other", "w")] {
        let err = env.store.add_working_copy(name, &env.wc_path(dir), Some(&on_x), &prov("a"));
        assert!(err.unwrap_err().to_string().contains("undone"));
    }
    assert_eq!(file(&wc, "typed.txt").as_deref(), Some("unsaved\n"));
    env.store.restore(&made, &prov("a")).unwrap();
    env.store.snapshot("w", &wc, &prov("a")).unwrap();
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "typed.txt").unwrap().unwrap(), b"unsaved\n");
}

#[test]
fn two_requests_at_once_never_share_a_name_or_a_directory() {
    for (name, dir) in [("W", "w"), ("W", "elsewhere"), ("other", "w"), ("w", "w")] {
        let (env, [x, y]) = two_changes();
        let wc = env.wc_path("w");
        let mut first = Other::paused(&env, "w", &wc, &["add", &x.commit_id], "tx.write.before", None);
        let mut second = Other::run(&env, name, &env.wc_path(dir), &["add", &y.commit_id], &[]);
        second.settle();
        first.go_on();
        let (first, second) = (first.end(), second.end());
        let why = format!("{name} at {dir}: {first:?} {second:?}");
        assert!(first.0.success() && !second.0.success(), "{why}");
        assert_whole(&env, "w", &wc, "x\n", &why);
        assert!(name == "w" || env.store.show(&Rev::WorkingCopy(name)).is_err(), "{why}");
    }
}

#[test]
fn a_request_killed_late_never_damages_a_copy_another_one_made() {
    let (env, [x, _]) = two_changes();
    let wc = env.wc_path("w");
    kill(&env, "w", &wc, &["add", &x.commit_id], "tx.write.before");
    let mut late =
        Other::paused(&env, "w", &wc, &["add", &x.commit_id], "wc.check_out.before", Some("tx.write.before"));
    let mut whole = Other::run(&env, "w", &wc, &["add", &x.commit_id], &[]);
    whole.settle();
    late.go_on();
    assert!(!late.end().0.success());
    let (status, said) = whole.end();
    assert!(status.success(), "{said}");
    assert_whole(&env, "w", &wc, "x\n", "made by the request that finished");
}

/// Runs an action that the system stops with a signal while it writes a file past `limit` bytes.
#[cfg(unix)]
fn killed_while_writing(env: &Env, wc: &Path, action: &[&str], limit: u64) {
    use std::os::unix::process::ExitStatusExt as _;
    let out = Command::new("sh")
        .args(["-c", &format!("ulimit -f {} && exec \"$@\"", limit / 512), "sh"])
        .arg(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
        .args(["git", &env.store.root().display().to_string(), "w", &wc.display().to_string()])
        .args(action)
        .output()
        .unwrap();
    // SIGXFSZ, the same number on Linux and Apple systems.
    assert_eq!(out.status.signal(), Some(25), "{:?} {}", out.status, String::from_utf8_lossy(&out.stderr));
}

#[cfg(unix)]
#[test]
fn a_process_killed_inside_a_file_write_never_leaves_half_a_file() {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let (old, new) = ("old line\n".repeat(200_000), "new line\n".repeat(200_000));
    let root = env.store.root_commit_id();
    let write_big = |on: &str, text: &str| {
        env.store.write_change(&Rev::Commit(on), &[("big.txt", Some(text.as_bytes()))], "big", &p).unwrap()
    };
    let base = write_big(&root, &old);
    let trunk = write_big(&base.commit_id, &new);
    let wc = env.wc_path("w");
    let on_base = Rev::Commit(&base.commit_id);

    killed_while_writing(&env, &wc, &["add", &base.commit_id], 256 * 1024);
    let store = env.reopen();
    // Asked for again, by whoever: the file is whole, on disk and in what the next snapshot saves.
    store.add_working_copy("w", &wc, Some(&on_base), &p).unwrap();
    store.snapshot("w", &wc, &p).unwrap();
    let saved = || String::from_utf8(store.read_file(&Rev::WorkingCopy("w"), "big.txt").unwrap().unwrap()).unwrap();
    assert!(saved() == old && file(&wc, "big.txt").unwrap() == old, "{} bytes saved", saved().len());

    store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&trunk.commit_id), &p).unwrap();
    killed_while_writing(&env, &wc, &["update"], 256 * 1024);
    let on_disk = file(&wc, "big.txt").map(|f| f.len());
    assert!(on_disk == Some(old.len()), "{on_disk:?} bytes left of {}", old.len());
    store.update("w", &wc, &p).unwrap();
    assert!(store.show(&Rev::WorkingCopy("w")).unwrap().conflicted_paths.is_empty());
    assert!(saved() == new && file(&wc, "big.txt").unwrap() == new, "{} bytes saved", saved().len());
}

#[test]
fn a_snapshot_that_waited_for_another_one_never_puts_old_files_back() {
    // The second snapshot starts while the first is held where it has not read the store yet, or is about to save.
    for point in ["wc.lock.before", "wc.snapshot.after", "tx.publish.before"] {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let wc = env.wc_path("w");
        env.store.add_working_copy("w", &wc, None, &p).unwrap();
        write(&wc, "f.txt", "0\n");
        env.store.snapshot("w", &wc, &p).unwrap();

        write(&wc, "f.txt", "1\n");
        let mut held = Other::paused(&env, "w", &wc, &["snapshot"], point, None);
        let mut second = Other::run(&env, "w", &wc, &["snapshot"], &[]);
        second.settle();
        held.go_on();
        for (status, said) in [held.end(), second.end()] {
            assert!(status.success(), "{point}: {said}");
        }
        assert_eq!(file(&wc, "f.txt").as_deref(), Some("1\n"), "{point}: on disk");
        let store = env.reopen();
        assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "f.txt").unwrap().unwrap(), b"1\n", "{point}: saved");
        let change = store.show(&Rev::WorkingCopy("w")).unwrap().change_id;
        assert_eq!(store.change_commits(&change).unwrap().len(), 1, "{point}: one version of the change");
    }
}

#[test]
fn describing_a_change_while_it_is_saved_keeps_one_version_of_it() {
    let (env, [x, _]) = two_changes();
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&x.commit_id)), &prov("a")).unwrap();
    write(&wc, "a.txt", "edited\n");
    let mut saving = Other::paused(&env, "w", &wc, &["snapshot"], "tx.publish.before", None);
    let mut describing = Other::run(&env, "w", &wc, &["describe", "words"], &[]);
    describing.settle();
    saving.go_on();
    for (status, said) in [saving.end(), describing.end()] {
        assert!(status.success(), "{said}");
    }
    let store = env.reopen();
    let change = store.show(&Rev::WorkingCopy("w")).unwrap();
    assert_eq!(store.change_commits(&change.change_id).unwrap(), vec![change.commit_id.clone()]);
    assert_eq!(change.description, "words");
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"edited\n");
}

/// A copy saved on `base`, whose change then moved onto `trunk`: its files are behind.
fn behind(base: &[(&str, &str)], trunk: &[(&str, Option<&str>)]) -> (Env, std::path::PathBuf) {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let base: Vec<_> = base.iter().map(|(path, text)| (*path, Some(text.as_bytes()))).collect();
    let base = env.store.write_change(&Rev::Commit(&root), &base, "base", &p).unwrap();
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&base.commit_id)), &p).unwrap();
    write(&wc, "mine.txt", "saved\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let trunk: Vec<_> = trunk.iter().map(|(path, text)| (*path, text.map(str::as_bytes))).collect();
    let trunk = env.store.write_change(&Rev::Commit(&base.commit_id), &trunk, "trunk", &p).unwrap();
    env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&trunk.commit_id), &p).unwrap();
    (env, wc)
}

/// Whether some version of `path` the working copy's change knows holds `text`.
fn holds(env: &Env, path: &str, text: &str) -> bool {
    let sides = env.store.conflict_sides(&Rev::WorkingCopy("w"), path).unwrap();
    sides.iter().flatten().any(|side| side == text.as_bytes())
}

/// The change of the copy `w`, as the store has it now.
fn change(env: &Env) -> ChangeInfo {
    env.store.show(&Rev::WorkingCopy("w")).unwrap()
}

/// Moves the change of the copy `w` onto a new commit on top of its parent.
fn move_on(env: &Env, files: &[(&str, Option<&[u8]>)]) {
    let parent = change(env).parent_commit_ids.remove(0);
    let next = env.store.write_change(&Rev::Commit(&parent), files, "next", &prov("a")).unwrap();
    env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&next.commit_id), &prov("a")).unwrap();
}

#[test]
fn a_write_that_lands_while_files_are_updated_is_never_lost() {
    for point in ["wc.check_out.before", "wc.place.before"] {
        for trunk in [Some("t1\n"), None] {
            let (env, wc) = behind(&[("t.txt", "t0\n")], &[("t.txt", trunk)]);
            let mut update = Other::paused(&env, "w", &wc, &["update"], point, None);
            write(&wc, "t.txt", "late\n");
            update.go_on();
            let (status, said) = update.end();
            let why = format!("{point} {trunk:?}: {said}");
            assert!(!status.success() && said.contains("t.txt changed"), "{why}");
            assert_eq!(file(&wc, "t.txt").as_deref(), Some("late\n"), "{why}");
            env.store.snapshot("w", &wc, &prov("a")).unwrap();
            assert!(holds(&env, "t.txt", "late\n"), "{why}: the late write is gone");
            env.store.update("w", &wc, &prov("a")).unwrap();
            assert!(file(&wc, "t.txt").unwrap().contains("late"), "{why}");
        }
    }
}

#[cfg(unix)]
#[test]
fn what_takes_the_place_of_a_file_while_files_are_updated_is_left_alone() {
    use std::os::unix::fs::FileTypeExt as _;
    // A pipe where a new file goes: it has no form in the store.
    let (env, wc) = behind(&[("t.txt", "t0\n")], &[("new.txt", Some("new\n"))]);
    let mut update = Other::paused(&env, "w", &wc, &["update"], "wc.check_out.before", None);
    let pipe = wc.join("new.txt");
    assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    update.go_on();
    let (status, said) = update.end();
    assert!(!status.success() && said.contains("new.txt changed"), "{said}");
    assert!(pipe.symlink_metadata().unwrap().file_type().is_fifo());

    // A link to a directory elsewhere, which holds the very file that the update removes.
    let (env, wc) = behind(&[("dir/b.txt", "b\n")], &[("dir/b.txt", None)]);
    let mut update = Other::paused(&env, "w", &wc, &["update"], "wc.check_out.before", None);
    let outside = env.dir.path().join("outside");
    std::fs::rename(wc.join("dir"), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, wc.join("dir")).unwrap();
    update.go_on();
    let (status, said) = update.end();
    assert!(!status.success() && said.contains("dir/b.txt changed"), "{said}");
    assert_eq!(file(&outside, "b.txt").as_deref(), Some("b\n"));
}

#[test]
fn a_file_the_store_does_not_know_is_never_replaced_and_blocks_only_the_update() {
    let trunk = [("mine.txt", Some("theirs\n")), ("run.log", Some("theirs\n")), ("z.txt", Some("z\n"))];
    let (env, wc) = behind(&[(".gitignore", "*.log\n")], &trunk);
    write(&wc, "run.log", "only here\n");
    write(&wc, "mine.txt", "typed\n");
    let p = prov("a");
    let mut saved = None;
    for _ in 0..4 {
        let err = env.store.update("w", &wc, &p).unwrap_err().to_string();
        assert!(err.contains("run.log is in the way"), "{err}");
        assert_eq!(file(&wc, "run.log").as_deref(), Some("only here\n"));
        assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "run.log").unwrap().unwrap(), b"theirs\n");
        // The edits are saved all the same, and once: trying again adds nothing to the change.
        assert!(holds(&env, "mine.txt", "typed\n"));
        assert_eq!(saved.get_or_insert_with(|| change(&env)), &change(&env));
        assert_eq!(env.store.snapshot("w", &wc, &p).unwrap().op_id, None);
    }
    std::fs::rename(wc.join("run.log"), env.dir.path().join("run.log")).unwrap();
    env.store.update("w", &wc, &p).unwrap();
    assert_eq!(file(&wc, "run.log").as_deref(), Some("theirs\n"));
    assert_eq!(file(&wc, "z.txt").as_deref(), Some("z\n"));
    assert_eq!(env.store.update("w", &wc, &p).unwrap(), env.store.snapshot("w", &wc, &p).unwrap(), "settled");
}

/// Every point of an update of eight files a process can die at.
fn update_points() -> impl Iterator<Item = String> {
    let placed = (1..=8).map(|n| format!("wc.placed#{n}"));
    let points = ["wc.check_out.before", "wc.check_out.after", "wc.place.before", "wc.finish.before", "wc.updated"];
    points.into_iter().map(String::from).chain(placed)
}

/// A copy with a conflict in `mine.txt`, whose update removes three files and writes five.
fn behind_by_eight_files() -> (Env, std::path::PathBuf) {
    let base = [
        ("a.txt", "a0\n"),
        ("b.txt", "b0\n"),
        ("c.txt", "c0\n"),
        ("gone.txt", "g\n"),
        ("mine.txt", "m0\n"),
        ("to/file", "d\n"),
    ];
    let trunk = [
        ("a.txt", Some("a1\n")),
        ("b.txt", Some("b1\n")),
        ("c.txt", None),
        ("c.txt/d.txt", Some("d\n")),
        ("gone.txt", None),
        ("mine.txt", Some("m1\n")),
        ("to/file", None),
        ("to", Some("f\n")),
    ];
    let (env, wc) = behind(&base, &trunk);
    assert_eq!(change(&env).conflicted_paths, vec!["mine.txt"]);
    (env, wc)
}

#[test]
fn an_update_cut_short_between_files_is_finished_by_the_next_one() {
    for point in update_points() {
        let (env, wc) = behind_by_eight_files();
        let before = change(&env);
        kill(&env, "w", &wc, &["update"], &point);
        let outcome = env.store.update("w", &wc, &prov("a")).unwrap();
        assert_eq!(outcome.change, before, "{point}: the change is as it was");
        for (path, want) in [("a.txt", "a1\n"), ("b.txt", "b1\n"), ("c.txt/d.txt", "d\n"), ("to", "f\n")] {
            assert_eq!(file(&wc, path).as_deref(), Some(want), "{point}: {path}");
        }
        assert_eq!(file(&wc, "gone.txt"), None, "{point}");
        let again = env.store.snapshot("w", &wc, &prov("a")).unwrap();
        assert_eq!((again.op_id, again.behind), (None, None), "{point}: settled");
    }
}

#[test]
fn a_copy_whose_update_stops_again_and_again_can_always_be_saved_by_the_next_process() {
    let trunk =
        [("a.txt", Some("a1\n")), ("b.txt", Some("b1\n")), ("build", Some("a file\n")), ("c.txt", Some("c1\n"))];
    let base = [("a.txt", "a0\n"), ("b.txt", "b0\n"), ("c.txt", "c0\n"), (".gitignore", "build/\n")];
    for refused in [false, true] {
        let (env, wc) = behind(&base, if refused { &trunk } else { &trunk[..2] });
        if refused {
            write(&wc, "build/out.o", "not saved\n");
        }
        for _ in 0..2 {
            if refused {
                let (status, said) = Other::run(&env, "w", &wc, &["update"], &[]).end();
                assert!(!status.success() && said.contains("build"), "{said}");
                // What another tool does: part of the update by hand.
                write(&wc, "a.txt", "a1\n");
            } else {
                kill(&env, "w", &wc, &["update"], "wc.placed");
            }
        }
        write(&wc, "mine.txt", "typed\n");
        let (status, said) = Other::run(&env, "w", &wc, &["snapshot"], &[]).end();
        assert!(status.success(), "refused {refused}: {said}");
        if refused {
            std::fs::remove_dir_all(wc.join("build")).unwrap();
        }
        let store = env.reopen();
        store.update("w", &wc, &prov("a")).unwrap();
        for (path, text) in [("a.txt", "a1\n"), ("b.txt", "b1\n"), ("mine.txt", "typed\n")] {
            assert_eq!(file(&wc, path).as_deref(), Some(text), "refused {refused}: {path}");
            let saved = store.read_file(&Rev::WorkingCopy("w"), path).unwrap();
            assert_eq!(saved.as_deref(), Some(text.as_bytes()), "refused {refused}: {path}");
        }
    }
}

#[test]
fn files_an_update_wrote_before_it_was_cut_short_are_never_taken_for_edits() {
    let next: &[(&str, Option<&[u8]>)] = &[("a.txt", Some(b"a2\n")), ("b.txt", None), ("gone.txt", Some(b"back\n"))];
    for point in update_points() {
        for then in ["moves on", "goes back", "is resolved", "moves on while the next update is cut short too"] {
            let (env, wc) = behind_by_eight_files();
            let p = prov("a");
            kill(&env, "w", &wc, &["update"], &point);
            match then {
                "goes back" => {
                    let rebased = env.store.oplog(1).unwrap().remove(0).id;
                    env.store.undo(&rebased, &p).unwrap();
                }
                "is resolved" => {
                    env.store.resolve_take(&Rev::WorkingCopy("w"), "mine.txt", 0, &p).unwrap();
                }
                _ => move_on(&env, next),
            }
            if then.ends_with("too") {
                kill(&env, "w", &wc, &["update"], "wc.placed#2");
                move_on(&env, &[("a.txt", Some(b"a3\n")), ("b.txt", Some(b"b3\n"))]);
            }
            let moved = change(&env);
            let why = format!("{point}, and the change {then}");
            let saved = env.store.snapshot("w", &wc, &p).unwrap();
            assert_eq!((saved.op_id, &saved.change), (None, &moved), "{why}");
            env.store.update("w", &wc, &p).unwrap();
            assert_eq!(change(&env), moved, "{why}");
            for path in ["a.txt", "b.txt", "gone.txt"] {
                let want = env.store.read_file(&Rev::WorkingCopy("w"), path).unwrap();
                assert_eq!(file(&wc, path).map(String::into_bytes), want, "{why}: {path}");
            }
        }
    }
}

#[test]
fn typing_what_an_interrupted_update_would_have_written_is_an_edit_once_it_was_saved_over() {
    let (env, wc) = behind(&[("t.txt", "t0\n")], &[("t.txt", Some("t1\n"))]);
    kill(&env, "w", &wc, &["update"], "wc.check_out.before");
    env.store.snapshot("w", &wc, &prov("a")).unwrap();
    move_on(&env, &[("t.txt", Some(b"t2\n"))]);
    write(&wc, "t.txt", "t1\n");
    env.store.snapshot("w", &wc, &prov("a")).unwrap();
    assert!(holds(&env, "t.txt", "t1\n"), "{:?}", change(&env));
}

#[test]
fn a_conflict_edited_after_its_update_was_cut_short_is_still_a_conflict() {
    let (env, wc) = behind(&[("mine.txt", "m0\n")], &[("mine.txt", Some("m1\n")), ("z.txt", Some("z\n"))]);
    kill(&env, "w", &wc, &["update"], "wc.placed#1");
    let markers = file(&wc, "mine.txt").unwrap();
    assert!(markers.contains("<<<<<<<"), "{markers}");
    write(&wc, "mine.txt", format!("above\n{markers}"));
    for _ in 0..2 {
        let saved = env.store.snapshot("w", &wc, &prov("a")).unwrap();
        assert_eq!(saved.change.conflicted_paths, vec!["mine.txt"]);
        assert!(holds(&env, "mine.txt", "above\nm1\n") && holds(&env, "mine.txt", "above\nsaved\n"));
    }
    env.store.update("w", &wc, &prov("a")).unwrap();
    assert!(file(&wc, "mine.txt").unwrap().starts_with("above\n<<<<<<<"));
}

#[test]
fn a_directory_and_a_file_of_one_name_never_leave_a_copy_stuck() {
    for (here, theirs) in [("a/new.txt", "a"), ("a", "a/new.txt")] {
        let (env, wc) = behind(&[("t.txt", "t0\n")], &[(theirs, Some("theirs\n"))]);
        write(&wc, here, "mine\n");
        env.store.update("w", &wc, &prov("a")).unwrap();
        let after = change(&env);
        assert!(!after.conflicted_paths.is_empty(), "{here} against {theirs}");
        let again = env.store.update("w", &wc, &prov("a")).unwrap();
        assert_eq!((again.op_id, again.change), (None, after), "{here} against {theirs}");
    }
}

#[cfg(unix)]
#[test]
fn what_is_typed_over_a_conflict_with_a_link_is_its_resolution() {
    let (env, wc) = behind(&[("guide.md", "0\n"), ("real.md", "r\n")], &[]);
    let p = prov("a");
    let parent = change(&env).parent_commit_ids.remove(0);
    let other = env.wc_path("other");
    env.store.add_working_copy("other", &other, Some(&Rev::Commit(&parent)), &p).unwrap();
    std::fs::remove_file(other.join("guide.md")).unwrap();
    std::os::unix::fs::symlink("real.md", other.join("guide.md")).unwrap();
    let link = env.store.snapshot("other", &other, &p).unwrap().change;
    write(&wc, "guide.md", "edited\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&link.commit_id), &p).unwrap();
    env.store.update("w", &wc, &p).unwrap();
    assert!(file(&wc, "guide.md").unwrap().starts_with("Conflict:"));
    assert_eq!(env.store.snapshot("w", &wc, &p).unwrap().change.conflicted_paths, vec!["guide.md"], "untouched");

    write(&wc, "guide.md", "my resolution\n");
    assert!(env.store.snapshot("w", &wc, &p).unwrap().change.conflicted_paths.is_empty());
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "guide.md").unwrap().unwrap(), b"my resolution\n");
}

#[test]
fn an_update_that_empties_a_directory_takes_it_away() {
    let (env, wc) = behind(&[("d/x.txt", "x\n"), ("d/y.txt", "y\n")], &[("d/x.txt", None), ("d/y.txt", None)]);
    env.store.update("w", &wc, &prov("a")).unwrap();
    assert!(!wc.join("d").exists());
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "d/x.txt").unwrap(), None);
}

#[test]
fn a_directory_where_a_file_or_a_conflict_was_is_saved_the_first_time() {
    let p = prov("a");
    let (env, wc) = behind(&[("a", "a0\n")], &[("a", None), ("a/u.txt", Some("u\n"))]);
    write(&wc, "a", "mine\n");
    env.store.update("w", &wc, &p).unwrap();
    assert_eq!(change(&env).conflicted_paths, vec!["a"]);
    std::fs::remove_file(wc.join("a")).unwrap();
    write(&wc, "a/u.txt", "u\n");
    write(&wc, "a/new.txt", "new\n");
    let saved = env.store.snapshot("w", &wc, &p).unwrap();
    assert!(saved.change.conflicted_paths.is_empty() && saved.behind.is_none(), "{saved:?}");
    for (path, text) in [("a/u.txt", "u\n"), ("a/new.txt", "new\n")] {
        assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), path).unwrap().unwrap(), text.as_bytes());
    }

    let (env, wc) = behind(&[("c", "c0\n")], &[("c", None), ("c/x.txt", Some("x\n"))]);
    kill(&env, "w", &wc, &["update"], "wc.placed#1");
    assert!(!wc.join("c").exists());
    write(&wc, "c/agent.txt", "first\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "c/agent.txt").unwrap().unwrap(), b"first\n");
}

#[test]
fn a_file_where_a_directory_with_a_conflict_in_it_was_is_saved() {
    let p = prov("a");
    let (env, wc) = behind(&[("d/x.txt", "x0\n")], &[("d/x.txt", Some("theirs\n"))]);
    write(&wc, "d/x.txt", "mine\n");
    env.store.update("w", &wc, &p).unwrap();
    assert_eq!(change(&env).conflicted_paths, vec!["d/x.txt"]);
    std::fs::remove_dir_all(wc.join("d")).unwrap();
    write(&wc, "d", "a file now\n");
    let saved = env.store.snapshot("w", &wc, &p).unwrap();
    assert!(saved.change.conflicted_paths.is_empty() && saved.behind.is_none(), "{saved:?}");
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "d").unwrap().unwrap(), b"a file now\n");
}

/// The copy `w`, behind by a change to `a.txt`, a conflict in `mine.txt` and a new file `zbuild`, where it has an ignored
/// directory: an update stops before that.
fn behind_and_blocked() -> (Env, std::path::PathBuf) {
    let base = [(".gitignore", "zbuild/\n"), ("a.txt", "a0\n"), ("mine.txt", "m0\n")];
    let trunk = [("a.txt", Some("a1\n")), ("mine.txt", Some("theirs\n")), ("zbuild", Some("z\n"))];
    let (env, wc) = behind(&base, &trunk);
    write(&wc, "mine.txt", "mine\n");
    env.store.snapshot("w", &wc, &prov("a")).unwrap();
    write(&wc, "zbuild/out.o", "built\n");
    (env, wc)
}

#[test]
fn what_is_done_to_files_a_stopped_update_wrote_is_an_edit() {
    for stop in ["refused", "killed"] {
        let (env, wc) = behind_and_blocked();
        let p = prov("a");
        if stop == "refused" {
            let err = env.store.update("w", &wc, &p).unwrap_err().to_string();
            assert!(err.contains("zbuild is in the way"), "{err}");
        } else {
            kill(&env, "w", &wc, &["update"], "wc.placed#2");
        }
        assert_eq!(file(&wc, "a.txt").as_deref(), Some("a1\n"), "{stop}");
        assert!(file(&wc, "mine.txt").unwrap().contains("<<<<<<<"), "{stop}");
        write(&wc, "a.txt", "a0\n");
        write(&wc, "mine.txt", "resolved\n");
        let saved = env.store.snapshot("w", &wc, &p).unwrap();
        assert!(saved.change.conflicted_paths.is_empty(), "{stop}: {saved:?}");
        std::fs::rename(wc.join("zbuild"), env.dir.path().join("zbuild")).unwrap();
        env.store.update("w", &wc, &p).unwrap();
        for (path, text) in [("a.txt", "a0\n"), ("mine.txt", "resolved\n"), ("zbuild", "z\n")] {
            assert_eq!(file(&wc, path).as_deref(), Some(text), "{stop}: {path}");
            assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), path).unwrap().unwrap(), text.as_bytes());
        }
    }
}

#[test]
fn files_a_stopped_update_never_wrote_are_not_taken_for_its_own_when_its_stage_is_gone() {
    let (env, wc) = behind_by_eight_files();
    let moved = change(&env);
    kill(&env, "w", &wc, &["update"], "wc.placed#1");
    let stage = env.dir.path().join("copies").join(".w.loom-update");
    std::fs::remove_dir_all(&stage).unwrap();
    // Files the update had not written yet are trunk's. One it had taken away now reads as deleted by the agent.
    let saved = env.store.snapshot("w", &wc, &prov("a")).unwrap();
    for path in ["a.txt", "b.txt"] {
        let want = env.store.read_file(&Rev::Commit(&moved.commit_id), path).unwrap();
        assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), path).unwrap(), want, "{path}");
    }
    assert!(saved.change.conflicted_paths.contains(&"c.txt".to_string()), "{saved:?}");
    env.store.update("w", &wc, &prov("a")).unwrap();
    assert_eq!(file(&wc, "a.txt").as_deref(), Some("a1\n"));
}

/// Every point a save can die at between taking the files in and keeping what it saw of them.
const AROUND_PUBLISHING: &[&str] =
    &["wc.finish.before", "tx.publish.before", "op_heads.add.before", "op_heads.remove_old.after", "tx.publish.after"];

#[test]
fn a_save_killed_around_publishing_counts_each_edit_once() {
    let p = prov("a");
    for point in AROUND_PUBLISHING {
        let (env, wc) = behind(&[("t.txt", "t0\n")], &[]);
        env.store.update("w", &wc, &p).unwrap();
        write(&wc, "t.txt", "wrong\n");
        write(&wc, "made.txt", "made\n");
        kill(&env, "w", &wc, &["snapshot"], point);
        write(&wc, "t.txt", "t0\n");
        std::fs::remove_file(wc.join("made.txt")).unwrap();
        let saved = env.store.snapshot("w", &wc, &p).unwrap();
        assert_eq!(saved.behind, None, "{point}");
        assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "t.txt").unwrap().unwrap(), b"t0\n", "{point}");
        assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "made.txt").unwrap(), None, "{point}");

        write(&wc, "t.txt", "first\n");
        kill(&env, "w", &wc, &["snapshot"], point);
        write(&wc, "t.txt", "second\n");
        // A second save dies too, after the state it began from was put back.
        kill(&env, "w", &wc, &["snapshot"], "wc.finish.before");
        let saved = env.store.snapshot("w", &wc, &p).unwrap();
        assert!(saved.change.conflicted_paths.is_empty() && saved.behind.is_none(), "{point}: {saved:?}");
        env.store.update("w", &wc, &p).unwrap();
        assert_eq!(file(&wc, "t.txt").as_deref(), Some("second\n"), "{point}");
        assert_eq!(file(&wc, "made.txt"), None, "{point}");
    }
}

/// The copy `w`, up to date with conflicts in `guide.md`, between a file and a link, and in `notes.md`, between
/// `mine` and `theirs`; `None` is a deletion.
#[cfg(unix)]
fn with_two_conflicts(mine: Option<&str>, theirs: Option<&str>) -> (Env, std::path::PathBuf) {
    let (env, wc) = behind(&[("guide.md", "0\n"), ("notes.md", "0\n")], &[("notes.md", theirs)]);
    let p = prov("a");
    let parent = change(&env).parent_commit_ids.remove(0);
    let other = env.wc_path("other");
    env.store.add_working_copy("other", &other, Some(&Rev::Commit(&parent)), &p).unwrap();
    std::fs::remove_file(other.join("guide.md")).unwrap();
    std::os::unix::fs::symlink("notes.md", other.join("guide.md")).unwrap();
    let link = env.store.snapshot("other", &other, &p).unwrap().change;
    write(&wc, "guide.md", "edited\n");
    match mine {
        Some(mine) => write(&wc, "notes.md", mine),
        None => std::fs::remove_file(wc.join("notes.md")).unwrap(),
    }
    env.store.snapshot("w", &wc, &p).unwrap();
    env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&link.commit_id), &p).unwrap();
    let updated = env.store.update("w", &wc, &p).unwrap();
    assert_eq!(updated.change.conflicted_paths, vec!["guide.md", "notes.md"]);
    (env, wc)
}

#[cfg(unix)]
#[test]
fn a_conflict_stays_one_whatever_its_text_holds_and_whatever_else_is_resolved() {
    let long = format!("<<<<<<< mine\n3\n=======\n{}\n{} x\n", "-".repeat(30), "<".repeat(20));
    for theirs in ["theirs\n", "<<<<<<< mine\n3\n=======\n", &long] {
        for typed in ["", "------\n", "typed\n------\n======\n"] {
            for resolve in [false, true] {
                let what = format!("{theirs:?}, {typed:?} typed, the other one resolved: {resolve}");
                let (env, wc) = with_two_conflicts(Some("mine\n"), Some(theirs));
                let save = |left: &[&str], above: &str| {
                    let saved = env.store.snapshot("w", &wc, &prov("a")).unwrap();
                    assert_eq!(saved.change.conflicted_paths, left, "{what}");
                    assert_eq!(saved.behind, None, "{what}");
                    for side in [theirs, "mine\n"] {
                        assert!(holds(&env, "notes.md", &format!("{above}{side}")), "{side:?} of {what}");
                    }
                };
                write(&wc, "notes.md", format!("{typed}{}", file(&wc, "notes.md").unwrap()));
                save(&["guide.md", "notes.md"], typed);
                if resolve {
                    write(&wc, "guide.md", "my resolution\n");
                }
                let left: &[&str] = if resolve { &["notes.md"] } else { &["guide.md", "notes.md"] };
                (0..3).for_each(|_| save(left, typed));
                // Typed again, once the sides hold what was typed first.
                write(&wc, "notes.md", format!("again\n{}", file(&wc, "notes.md").unwrap()));
                (0..2).for_each(|_| save(left, &format!("again\n{typed}")));
            }
        }
    }
}

/// What happens today, kept as a test until such markers are reported: a line as long as the markers, typed between
/// them, makes them unreadable. The file is then saved as typed, markers included, and the conflict's sides are gone;
/// nothing typed is lost.
#[cfg(unix)]
#[test]
fn a_line_as_long_as_the_markers_typed_between_them_is_saved_as_typed() {
    let (env, wc) = with_two_conflicts(Some("mine\n"), Some("theirs\n"));
    let marked = file(&wc, "notes.md").unwrap();
    let (head, tail) = marked.split_at(marked.find("\n").unwrap() + 1);
    let typed = format!("{head}----------\n{tail}");
    write(&wc, "notes.md", &typed);
    let saved = env.store.snapshot("w", &wc, &prov("a")).unwrap();
    assert_eq!(saved.change.conflicted_paths, vec!["guide.md"]);
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "notes.md").unwrap().unwrap(), typed.as_bytes());
    env.store.update("w", &wc, &prov("a")).unwrap();
    assert_eq!(file(&wc, "notes.md").unwrap(), typed);
}

#[cfg(unix)]
#[test]
fn a_conflict_with_a_deleted_side_keeps_its_sides_when_another_is_resolved() {
    // A side with lines like markers makes the markers longer than jj reads them once another conflict goes.
    let marked = "<<<<<<< mine\n3\n=======\n";
    for (mine, theirs) in [(Some(marked), None), (None, Some(marked)), (Some("mine\n"), None)] {
        let (env, wc) = with_two_conflicts(mine, theirs);
        write(&wc, "guide.md", "my resolution\n");
        for _ in 0..3 {
            let saved = env.store.snapshot("w", &wc, &prov("a")).unwrap();
            assert_eq!(saved.change.conflicted_paths, vec!["notes.md"], "{mine:?}");
            let mut sides = env.store.conflict_sides(&Rev::WorkingCopy("w"), "notes.md").unwrap();
            let mut want = vec![mine.map(|t| t.as_bytes().to_vec()), theirs.map(|t| t.as_bytes().to_vec())];
            sides.sort();
            want.sort();
            assert_eq!(sides, want, "{mine:?}: the deleted side is no empty file");
        }
    }
}

#[test]
fn a_resolution_with_lines_shorter_than_any_marker_is_saved_as_typed() {
    let (env, wc) = behind(&[("m.txt", "0\n")], &[("m.txt", Some("theirs\n"))]);
    write(&wc, "m.txt", "mine\n");
    env.store.update("w", &wc, &prov("a")).unwrap();
    assert_eq!(change(&env).conflicted_paths, vec!["m.txt"]);
    let typed = "<\nleft\n|\nbase\n=\nright\n>\n";
    write(&wc, "m.txt", typed);
    let saved = env.store.snapshot("w", &wc, &prov("a")).unwrap();
    assert!(saved.change.conflicted_paths.is_empty(), "{saved:?}");
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "m.txt").unwrap().unwrap(), typed.as_bytes());
}

/// The text of a conflict between `first` and `second` over `base` in git's style, `None` being a deletion.
fn git_style(first: Option<&str>, base: &str, second: Option<&str>) -> String {
    let side = |text: Option<&str>| text.unwrap_or_default().to_string();
    format!("<<<<<<< a\n{}||||||| base\n{base}=======\n{}>>>>>>> b\n", side(first), side(second))
}

#[test]
fn a_conflict_whose_file_shows_its_sides_in_another_order_is_the_same_conflict() {
    for (mine, theirs) in [(Some("mine\n"), Some("theirs\n")), (None, Some("theirs\n")), (Some("mine\n"), None)] {
        let what = format!("{mine:?} against {theirs:?}");
        let trunk = [("notes.md", theirs)];
        let (env, wc) = behind(&[("notes.md", "0\n")], &trunk);
        match mine {
            Some(mine) => write(&wc, "notes.md", mine),
            None => std::fs::remove_file(wc.join("notes.md")).unwrap(),
        }
        env.store.update("w", &wc, &prov("a")).unwrap();
        let conflict = change(&env);
        assert_eq!(conflict.conflicted_paths, vec!["notes.md"], "{what}");
        let sides = |env: &Env| {
            let mut sides = env.store.conflict_sides(&Rev::WorkingCopy("w"), "notes.md").unwrap();
            sides.sort();
            sides
        };
        let before = sides(&env);
        // Both orders: one of them is the other way round from how the file was written.
        for (first, second) in [(mine, theirs), (theirs, mine)] {
            write(&wc, "notes.md", git_style(first, "0\n", second));
            let saved = env.store.snapshot("w", &wc, &prov("a")).unwrap();
            assert_eq!((saved.op_id, saved.change), (None, conflict.clone()), "{what}: nothing to save");
            assert_eq!(sides(&env), before, "{what}: no side became another, nor a deleted one an empty file");
        }
        move_on(&env, &[("other.txt", Some(b"o\n"))]);
        env.store.update("w", &wc, &prov("a")).unwrap();
        assert_eq!(file(&wc, "other.txt").as_deref(), Some("o\n"), "{what}: updated on the first try");
        assert_eq!(sides(&env), before, "{what}");
    }
}

#[cfg(unix)]
#[test]
fn a_deletion_against_a_change_of_mode_stays_a_conflict_though_its_file_is_empty() {
    use std::os::unix::fs::PermissionsExt as _;
    let (env, wc) = behind(&[("run.sh", "0\n")], &[("run.sh", None)]);
    std::fs::set_permissions(wc.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let updated = env.store.update("w", &wc, &prov("a")).unwrap();
    assert_eq!(updated.change.conflicted_paths, vec!["run.sh"]);
    assert_eq!(file(&wc, "run.sh").unwrap(), "");
    for _ in 0..3 {
        let saved = env.store.snapshot("w", &wc, &prov("a")).unwrap();
        assert_eq!(saved.change.conflicted_paths, vec!["run.sh"]);
        assert_eq!(saved.behind, None);
    }
}

#[test]
fn a_change_that_moves_while_its_files_are_saved_keeps_the_edit() {
    let (env, wc) = behind(&[("t.txt", "t0\n")], &[("t.txt", Some("t1\n"))]);
    let p = prov("a");
    env.store.update("w", &wc, &p).unwrap();
    let mut now = change(&env);
    let (id, parent) = (now.change_id, now.parent_commit_ids.remove(0));
    let next = env.store.write_change(&Rev::Commit(&parent), &[("t.txt", Some(b"t2\n"))], "next", &p).unwrap();
    // The rebase runs between the walk of the files and the save, then the other way round.
    for (held, point) in [("snapshot", "wc.snapshot.after"), ("rebase", "tx.publish.before")] {
        let onto = if held == "snapshot" { &next.commit_id } else { &parent };
        let actions: [&[&str]; 2] = [&["snapshot"], &["rebase", &id, onto]];
        let (first, second) = if held == "snapshot" { (actions[0], actions[1]) } else { (actions[1], actions[0]) };
        write(&wc, "mine.txt", format!("typed before the {held}\n"));
        let mut first = Other::paused(&env, "w", &wc, first, point, None);
        let mut second = Other::run(&env, "w", &wc, second, &[]);
        second.settle();
        first.go_on();
        for (status, said) in [first.end(), second.end()] {
            assert!(status.success(), "{held}: {said}");
        }
        let now = change(&env);
        assert_eq!(&now.parent_commit_ids, std::slice::from_ref(onto), "{held}: the change moved");
        assert_eq!(env.store.change_commits(&now.change_id).unwrap(), vec![now.commit_id], "{held}: one version");
        let typed = format!("typed before the {held}\n");
        assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "mine.txt").unwrap().unwrap(), typed.as_bytes());
        env.store.update("w", &wc, &p).unwrap();
        assert_eq!(file(&wc, "mine.txt"), Some(typed), "{held}: still on disk");
    }
}

#[test]
fn copies_that_save_while_their_changes_are_restacked_lose_no_edit_and_no_file_changes_under_them() {
    const COPIES: usize = 5;
    const EDITS: usize = 12;
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let mut trunk = env.store.write_change(&Rev::Commit(&root), &[("t.txt", Some(b"0\n"))], "0", &p).unwrap();
    // A stack: each copy's change is on top of the one before it, so every save moves all changes above it.
    let mut below = trunk.commit_id.clone();
    let mut copies = vec![];
    for n in 0..COPIES {
        let (name, dir) = (format!("w{n}"), env.wc_path(&format!("w{n}")));
        below = env.store.add_working_copy(&name, &dir, Some(&Rev::Commit(&below)), &p).unwrap().commit_id;
        copies.push((name, dir));
    }
    std::thread::scope(|scope| {
        for (n, (name, dir)) in copies.iter().enumerate() {
            let (store, p) = (env.reopen(), &p);
            scope.spawn(move || {
                for i in 0..EDITS {
                    write(dir, &format!("{n}/{i}.txt"), format!("{i}\n"));
                    write(dir, &format!("{n}/last.txt"), format!("{i}\n"));
                    store.snapshot(name, dir, p).unwrap();
                    assert_eq!(file(dir, "t.txt").as_deref(), Some("0\n"), "{name}: changed without an update");
                }
            });
        }
        for i in 1..EDITS {
            let text = format!("{i}\n");
            let files = [("t.txt", Some(text.as_bytes()))];
            trunk = env.store.write_change(&Rev::Commit(&trunk.commit_id), &files, &text, &p).unwrap();
            env.store.rebase(&Rev::WorkingCopy("w0"), &Rev::Commit(&trunk.commit_id), &p).unwrap();
        }
    });
    for (n, (name, dir)) in copies.iter().enumerate() {
        let mut expected: Vec<_> = (0..EDITS).map(|i| format!("{n}/{i}.txt")).collect();
        expected.extend([format!("{n}/last.txt"), "t.txt".to_string()]);
        let mut found = files_under(dir);
        expected.sort();
        found.sort();
        assert_eq!(found, expected, "{name}: only its own files, without an update");
        env.store.update(name, dir, &p).unwrap();
        for below in 0..=n {
            for i in 0..EDITS {
                assert_eq!(file(dir, &format!("{below}/{i}.txt")), Some(format!("{i}\n")), "{name}: an edit is gone");
            }
            assert_eq!(file(dir, &format!("{below}/last.txt")), Some(format!("{}\n", EDITS - 1)), "{name}");
        }
        assert_eq!(file(dir, "t.txt"), Some(format!("{}\n", EDITS - 1)), "{name}");
        let change = env.store.show(&Rev::WorkingCopy(name)).unwrap();
        assert!(change.conflicted_paths.is_empty(), "{change:?}");
        assert_eq!(env.store.change_commits(&change.change_id).unwrap(), vec![change.commit_id], "{name}");
    }
}

#[test]
fn tracked_files_stay_in_the_change_when_their_directory_becomes_a_repository() {
    let (env, wc) = behind(&[("lib/a.rs", "0\n"), ("lib/b.rs", "0\n")], &[("lib/c.rs", Some("c\n"))]);
    let p = prov("a");
    write(&wc, "lib/.git/HEAD", "ref: refs/heads/main\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    assert_eq!(env.store.nested_backup("w").unwrap(), None, "everything there is in the change");
    write(&wc, "lib/a.rs", "1\n");
    write(&wc, "lib/new.rs", "new\n");
    std::fs::remove_file(wc.join("lib/b.rs")).unwrap();
    // A second time, with a file the update itself wrote there.
    for c in ["c\n", "c2\n"] {
        env.store.update("w", &wc, &p).unwrap();
        write(&wc, "lib/c.rs", c);
        let out = env.store.snapshot("w", &wc, &p).unwrap();
        assert_eq!(out.nested_repos, vec!["lib"]);
        let read = |rev: &Rev<'_>, path: &str| env.store.read_file(rev, path).unwrap();
        let w = Rev::WorkingCopy("w");
        assert_eq!(read(&w, "lib/a.rs").as_deref(), Some(b"1\n".as_slice()));
        assert_eq!(read(&w, "lib/b.rs"), None, "deleted by whoever works there");
        assert_eq!(read(&w, "lib/c.rs").as_deref(), Some(c.as_bytes()));
        assert_eq!(read(&w, "lib/new.rs"), None, "not part of the change");
        let backup = env.store.nested_backup("w").unwrap().unwrap();
        assert_eq!(read(&Rev::Commit(&backup), "lib/new.rs").as_deref(), Some(b"new\n".as_slice()));
        assert_eq!(env.store.snapshot("w", &wc, &p).unwrap().op_id, None);
    }
}

/// Whether this file system tells `x` from `X`.
fn tells_case_apart(env: &Env) -> bool {
    write(env.dir.path(), "probe", "");
    !env.dir.path().join("PROBE").exists()
}

#[test]
fn files_this_disk_cannot_tell_apart_are_refused_never_dropped() {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let both = [("x.txt", Some(b"lower\n".as_slice())), ("X.txt", Some(b"upper\n"))];
    let both = env.store.write_change(&Rev::Commit(&root), &both, "both", &p).unwrap();
    let wc = env.wc_path("w");
    let made = env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&both.commit_id)), &p);
    if tells_case_apart(&env) {
        made.unwrap();
        assert_eq!(file(&wc, "X.txt").as_deref(), Some("upper\n"));
    } else {
        assert!(made.unwrap_err().to_string().contains("does not tell"));
        assert!(env.store.show(&Rev::WorkingCopy("w")).is_err());
    }

    // The same for a rename that changes only the case, when a moved change brings it in.
    let (env, wc) = behind(&[("x.txt", "0\n")], &[("x.txt", None), ("X.txt", Some("0\n"))]);
    let change = env.store.show(&Rev::WorkingCopy("w")).unwrap();
    let updated = env.store.update("w", &wc, &p);
    if tells_case_apart(&env) {
        assert_eq!(updated.unwrap().change, change);
    } else {
        let err = updated.unwrap_err().to_string();
        assert!(err.contains("X.txt is in the way") && err.contains("renaming it is enough"), "{err}");
        assert_eq!(env.store.snapshot("w", &wc, &p).unwrap().op_id, None);
        assert_eq!(file(&wc, "x.txt").as_deref(), Some("0\n"));
        assert_eq!(env.store.show(&Rev::WorkingCopy("w")).unwrap(), change, "nothing recorded as deleted");
        std::fs::rename(wc.join("x.txt"), wc.join("renamed")).unwrap();
        std::fs::rename(wc.join("renamed"), wc.join("X.txt")).unwrap();
        assert_eq!(env.store.update("w", &wc, &p).unwrap().change, change);
        assert_eq!(file(&wc, "X.txt").as_deref(), Some("0\n"));
    }
}

#[cfg(unix)]
#[test]
fn an_update_never_writes_through_a_symlink_out_of_the_copy() {
    let (env, wc) = behind(&[(".gitignore", "dir\n")], &[("dir/b.txt", Some("theirs\n"))]);
    let outside = env.dir.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, wc.join("dir")).unwrap();
    let err = env.store.update("w", &wc, &prov("a")).unwrap_err().to_string();
    assert!(err.contains("dir/b.txt is in the way"), "{err}");
    assert_eq!(files_under(&outside), Vec::<String>::new());
}

#[cfg(unix)]
#[test]
fn an_update_keeps_links_modes_and_files_made_executable_meanwhile() {
    use std::os::unix::fs::PermissionsExt as _;
    let (env, wc) = behind(&[("run.sh", "0\n"), ("other.sh", "0\n")], &[("run.sh", Some("1\n"))]);
    let mode = |name: &str| std::fs::metadata(wc.join(name)).unwrap().permissions().mode() & 0o111;
    std::os::unix::fs::symlink("other.sh", wc.join("link")).unwrap();
    let mut update = Other::paused(&env, "w", &wc, &["update"], "wc.place.before", None);
    std::fs::set_permissions(wc.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    update.go_on();
    assert!(update.end().1.contains("run.sh changed"));
    env.store.update("w", &wc, &prov("a")).unwrap();
    assert_eq!(file(&wc, "run.sh").as_deref(), Some("1\n"));
    assert_ne!(mode("run.sh"), 0, "the change of mode is carried onto the moved change");
    let other = env.wc_path("other");
    let change = env.store.show(&Rev::WorkingCopy("w")).unwrap().change_id;
    env.store.edit_working_copy("other", &other, &Rev::Change(&change), &prov("a")).unwrap();
    assert_ne!(std::fs::metadata(other.join("run.sh")).unwrap().permissions().mode() & 0o111, 0);
    assert_eq!(std::fs::read_link(other.join("link")).unwrap(), Path::new("other.sh"));
}

#[test]
fn two_processes_that_make_one_store_at_once_leave_one_that_opens() {
    for point in ["write_atomic.rename.before", "store.init.before"] {
        let dir = loom_vcs_fixtures::scratch();
        let (root, wc) = (dir.path().join("store"), dir.path().join("w"));
        let mut first = Other::paused_in(&root, "w", &wc, &["init"], point, None);
        let (status, said) = Other::run_in(&root, "w", &wc, &["init"], &[]).end();
        assert!(status.success(), "{point}: {said}");
        first.go_on();
        let (status, said) = first.end();
        assert!(!status.success() && said.contains("already exists"), "{point}: {said}");
        Repo::open(&root, &common::opts(1)).unwrap_or_else(|e| panic!("{point}: {e}"));
        let left: Vec<_> = dir.path().read_dir().unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["store"], "{point}");
    }
}
