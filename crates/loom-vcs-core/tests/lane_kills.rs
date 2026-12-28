//! Copies on disk killed at every point a run passes: before each step of an operation or a prune, inside the
//! directory backend's steps, and in the history's publish, each in a real child process the kernel stops. The next
//! run in another process finishes what the killed one began, and nothing a person wrote is lost.

#![cfg(all(unix, feature = "test-fault"))]

#[path = "../src/bin/lane_child/history.rs"]
mod history;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use loom_vcs_core::fault::KILLED_AT;
use loom_vcs_core::lanes::backend::CopyBackend;
use loom_vcs_core::lanes::decide::area::AreaEntry;
use loom_vcs_core::lanes::decide::prune::Location;
use loom_vcs_core::lanes::engine::{Lanes, Op, PruneOptions, PruneStep, Step, prune};
use loom_vcs_core::lanes::history::{ChangeTree, File, History};
use loom_vcs_core::lanes::ids::{ChangeId, CopyId};
use loom_vcs_core::lanes::lane::{Lane, LaneState};
use loom_vcs_core::wc::disk::{DiskBackend, Settings, points};

use self::history::DurableHistory;

/// 2100-01-01, in nanoseconds since the Unix epoch, as the child's clock: no file a test wrote is too recent to read.
const FAR_FUTURE: i128 = 4_102_444_800 * 1_000_000_000;

/// Every point a child can be killed at.
fn every_point() -> Vec<String> {
    use Step::*;
    let steps = [
        Cleanup,
        Recover,
        Ready,
        Save,
        Build,
        WritePending,
        Act,
        Check,
        Finish,
        WindowCapture,
        SwapBack,
        RetireNext,
        DropNext,
        RenameBack,
    ];
    let prune_steps = [
        PruneStep::Look,
        PruneStep::Move,
        PruneStep::Fence,
        PruneStep::Capture,
        PruneStep::Commit,
        PruneStep::Remove,
        PruneStep::RemoveRoot,
        PruneStep::Clear,
    ];
    let lane = steps.iter().map(|s| format!("lane.{s:?}"));
    let prune = prune_steps.iter().map(|s| format!("prune.{s:?}"));
    let disk = points::ALL.iter().map(|p| p.to_string());
    lane.chain(prune).chain(disk).chain(["history.publish".to_string()]).collect()
}

/// A scratch folder with a journaled history whose change holds `a.txt` and `d/b.txt`, and this process's view of it.
struct Scratch {
    dir: tempfile::TempDir,
    history: DurableHistory,
    backend: DiskBackend,
    change: ChangeId,
}

impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["copies", "areas"] {
            std::fs::create_dir(dir.path().join(folder)).unwrap();
        }
        let history = DurableHistory::open(&dir.path().join("history")).unwrap();
        let backend = DiskBackend::new(settings(dir.path()));
        let mut scratch = Self { dir, history, backend, change: ChangeId::new(b"c1").unwrap() };
        scratch.move_change("1");
        scratch
    }

    fn lanes(&mut self) -> Lanes<'_> {
        Lanes::new(&mut self.history, &mut self.backend)
    }

    /// Another writer moves the change's files to hold `text`.
    fn move_change(&mut self, text: &str) {
        let trees = self.history.trees_mut();
        let empty = trees.empty_tree().unwrap();
        let file = || Some(File::normal(text.as_bytes()));
        let tree = trees.edit(&empty, &[("a.txt".into(), file()), ("d/b.txt".into(), file())]).unwrap();
        let change = self.change.clone();
        self.history.set_change(&change, ChangeTree::One(tree)).unwrap();
    }

    /// A copy made in this process, with a person's file written into it.
    fn copy_with_a_file(&mut self) -> CopyId {
        let change = self.change.clone();
        let (copy, report) = self.lanes().create("main", &change).unwrap();
        assert!(report.published, "{report:?}");
        std::fs::write(self.at_name(copy).join("mine.txt"), "edit").unwrap();
        copy
    }

    fn lane(&mut self, copy: CopyId) -> Lane {
        self.lanes().lane(copy).unwrap()
    }

    fn at_name(&mut self, copy: CopyId) -> PathBuf {
        DiskBackend::path_of(&self.lane(copy).place).unwrap()
    }

    fn read(&mut self, copy: CopyId, path: &str) -> Option<String> {
        std::fs::read_to_string(self.at_name(copy).join(path)).ok()
    }

    fn change_file(&self, path: &str) -> Option<String> {
        let head = self.history.head().unwrap();
        let ChangeTree::One(tree) = self.history.change_tree(&head, &self.change).unwrap() else { panic!("no tree") };
        let file = self.history.trees().file(&tree, path).unwrap();
        file.map(|f| String::from_utf8(f.bytes.into_vec()).unwrap())
    }

    /// Runs `action` on `copy` in a child killed at `at`. Returns whether it got there; a child that did not ends
    /// its run.
    fn kill(&mut self, action: &str, copy: CopyId, at: &str) -> bool {
        let out = Command::new(env!("CARGO_BIN_EXE_loom-vcs-lane-child"))
            .args([self.dir.path().as_os_str(), action.as_ref(), copy.0.to_string().as_ref()])
            .env("LOOM_VCS_KILL_AT", at)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains(&format!("{KILLED_AT}{at}")) {
            return true;
        }
        assert!(out.status.success(), "{action} at {at}: {stderr}");
        false
    }

    /// This process starts again, as the next one would after the kill: what it held in memory is gone.
    fn restart(&mut self) {
        self.history = DurableHistory::open(&self.dir.path().join("history")).unwrap();
        self.backend = DiskBackend::new(settings(self.dir.path()));
    }

    /// Every slot in the copy's area holds a retired generation or an entry recorded as another process's, and each
    /// retired generation is in its slot: nothing leaked, and a prune will find each one.
    fn assert_no_leak(&mut self, copy: CopyId) {
        let place = self.lane(copy).place;
        let lanes = self.history.head().unwrap().lanes;
        let retired = lanes.retired(self.history.nodes(), copy).unwrap();
        for item in self.backend.area(&place).unwrap() {
            if let AreaEntry::Slot { generation, .. } = item.entry {
                let foreign = lanes.is_foreign(self.history.nodes(), copy, &item.binding).unwrap();
                assert!(
                    foreign || retired.iter().any(|r| r.slot == generation),
                    "slot {generation} is named by no lane"
                );
            }
        }
        for r in &retired {
            let found = self.backend.locate(&place, r).unwrap().location;
            assert_eq!(found, Location::Slot, "retired generation {} is not in slot {}", r.generation.id, r.slot);
        }
    }
}

/// What each lease probe answered, by the area it was asked about, for the report of a failed check.
static PROBED: Mutex<Vec<(PathBuf, String)>> = Mutex::new(vec![]);

fn settings(scratch: &Path) -> Settings {
    let mut settings = Settings::new(scratch.join("copies"), scratch.join("areas"));
    settings.now = Arc::new(|| FAR_FUTURE);
    let probe = settings.leases.clone();
    settings.leases = Arc::new(move |area: &Path| {
        let answer = probe(area);
        PROBED.lock().unwrap().push((area.to_path_buf(), format!("{answer:?}")));
        answer
    });
    settings
}

/// Kills a fresh scratch's run at every point and occurrence it passes, then checks what the next run leaves. Returns
/// the points it was killed at.
fn kill_everywhere(
    action: &str,
    prepare: impl Fn(&mut Scratch) -> CopyId,
    finish: impl Fn(&mut Scratch, CopyId, &str),
) -> BTreeSet<String> {
    let mut killed = BTreeSet::new();
    for point in every_point() {
        for nth in 1.. {
            let at = format!("{point}#{nth}");
            let mut scratch = Scratch::new();
            let copy = prepare(&mut scratch);
            let got_there = scratch.kill(action, copy, &at);
            scratch.restart();
            finish(&mut scratch, copy, &at);
            if !got_there {
                break;
            }
            killed.insert(point.clone());
        }
    }
    killed
}

/// The leases and the processes holding each entry of `dir`, for a failure to show why a lease was refused.
fn who_holds(dir: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let entries: Vec<(PathBuf, u64, u64, u64)> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter_map(|e| e.metadata().ok().map(|m| (e.path(), m.dev(), m.ino(), m.nlink())))
        .collect();
    let mut out = format!("entries (path, dev, ino, links): {entries:?}\n");
    for (area, answer) in PROBED.lock().unwrap().iter().filter(|(area, _)| dir.starts_with(area)) {
        out.push_str(&format!("lease probe on {area:?}: {answer}\n"));
    }
    let held = |dev: u64, ino: u64| entries.iter().any(|(_, d, i, _)| *d == dev && *i == ino);
    #[cfg(target_os = "linux")]
    for (path, ..) in &entries {
        out.push_str(&format!("lease now on {path:?}: {}\n", lease_now(path)));
    }
    let locks = std::fs::read_to_string("/proc/locks").unwrap_or_default();
    for line in locks.lines() {
        if entries.iter().any(|(_, _, ino, _)| line.contains(&format!(":{ino} "))) {
            out.push_str(&format!("lock: {line}\n"));
        }
    }
    // Matched by inode, so a descriptor or mapping opened through another of the file's names shows too.
    for proc in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let comm = std::fs::read_to_string(proc.path().join("comm")).unwrap_or_default();
        for fd in std::fs::read_dir(proc.path().join("fd")).into_iter().flatten().flatten() {
            if let Ok(meta) = std::fs::metadata(fd.path())
                && held(meta.dev(), meta.ino())
            {
                let target = std::fs::read_link(fd.path()).unwrap_or_default();
                out.push_str(&format!("open: {:?} {} {target:?}\n", proc.file_name(), comm.trim()));
            }
        }
        if let Ok(maps) = std::fs::read_to_string(proc.path().join("maps")) {
            for line in maps.lines() {
                let ino = line.split_whitespace().nth(4).and_then(|i| i.parse::<u64>().ok());
                if ino.is_some_and(|ino| entries.iter().any(|(_, _, i, _)| *i == ino)) {
                    out.push_str(&format!("mapped: {:?} {} {line}\n", proc.file_name(), comm.trim()));
                }
            }
        }
    }
    out
}

/// Whether the kernel gives a write lease on `path` now, which tells a holder that has gone from one still there.
#[cfg(target_os = "linux")]
fn lease_now(path: &Path) -> String {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    let file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(e) => return format!("open: {e}"),
    };
    match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK) } {
        0 => {
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
            "granted".into()
        }
        _ => format!("refused: {}", std::io::Error::last_os_error()),
    }
}

fn assert_passed(killed: &BTreeSet<String>, expected: &[&str]) {
    let missing: Vec<_> = expected.iter().filter(|p| !killed.contains(**p)).collect();
    assert!(missing.is_empty(), "never killed at {missing:?}; killed at {killed:?}");
}

#[test]
fn an_update_killed_anywhere_is_finished_by_the_next_and_keeps_what_was_written() {
    let prepare = |s: &mut Scratch| {
        let copy = s.copy_with_a_file();
        s.move_change("2");
        copy
    };
    let finish = |s: &mut Scratch, copy: CopyId, at: &str| {
        let report = s.lanes().update(copy).unwrap();
        assert_eq!(report.obstruction, None, "killed at {at}");
        assert_eq!(s.lane(copy).pending, None, "killed at {at}");
        assert_eq!(s.read(copy, "a.txt").as_deref(), Some("2"), "killed at {at}");
        assert_eq!(s.read(copy, "mine.txt").as_deref(), Some("edit"), "killed at {at}");
        assert_eq!(s.change_file("mine.txt").as_deref(), Some("edit"), "killed at {at}");
        s.assert_no_leak(copy);
    };
    let killed = kill_everywhere("update", prepare, finish);
    let expected = [
        "lane.Cleanup",
        "lane.Save",
        "lane.Build",
        "lane.WritePending",
        "lane.Act",
        "lane.Check",
        "lane.Finish",
        points::BUILD_LOGGED,
        points::BUILD_SLOT,
        points::BUILD_FILE,
        points::BUILD_WRITTEN,
        points::CAPTURE_FILE,
        "history.publish",
    ];
    assert_passed(&killed, &expected);
}

#[test]
fn a_create_killed_anywhere_is_finished_by_the_next() {
    let prepare = |s: &mut Scratch| {
        let change = s.change.clone();
        s.lanes().reserve("main", &change).unwrap()
    };
    let finish = |s: &mut Scratch, copy: CopyId, at: &str| {
        let report = s.lanes().start(copy, Op::Create).unwrap().finish().unwrap();
        assert_eq!(report.obstruction, None, "killed at {at}");
        assert_eq!(s.lane(copy).state, LaneState::Active, "killed at {at}");
        assert_eq!(s.read(copy, "a.txt").as_deref(), Some("1"), "killed at {at}");
        s.assert_no_leak(copy);
    };
    let killed = kill_everywhere("create", prepare, finish);
    assert_passed(&killed, &["lane.Build", "lane.Act", points::BUILD_FILE, "history.publish"]);
}

#[test]
fn an_archive_killed_anywhere_is_finished_by_the_next_and_keeps_what_was_written() {
    let prepare = |s: &mut Scratch| s.copy_with_a_file();
    let finish = |s: &mut Scratch, copy: CopyId, at: &str| {
        let report = s.lanes().archive(copy).unwrap();
        assert_eq!(report.obstruction, None, "killed at {at}");
        assert_eq!(s.lane(copy).state, LaneState::Archived, "killed at {at}");
        assert!(!s.dir.path().join("copies/main").exists(), "killed at {at}: the name is free");
        assert_eq!(s.change_file("mine.txt").as_deref(), Some("edit"), "killed at {at}");
        s.assert_no_leak(copy);
    };
    let killed = kill_everywhere("archive", prepare, finish);
    assert_passed(&killed, &["lane.Save", "lane.Act", points::CAPTURE_FILE, "history.publish"]);
}

#[test]
fn a_prune_killed_anywhere_is_finished_by_the_next_and_frees_only_what_was_saved() {
    let prepare = |s: &mut Scratch| {
        let copy = s.copy_with_a_file();
        s.move_change("2");
        assert!(s.lanes().update(copy).unwrap().published);
        copy
    };
    let finish = |s: &mut Scratch, copy: CopyId, at: &str| {
        let place = s.lane(copy).place;
        // The second run frees what the first set aside.
        let reports: Vec<_> =
            (0..2).map(|_| prune(&mut s.history, &mut s.backend, copy, PruneOptions::default()).unwrap()).collect();
        let lanes = s.history.head().unwrap().lanes;
        assert_eq!(lanes.retired(s.history.nodes(), copy).unwrap(), vec![], "killed at {at}: every generation freed");
        let prune_area = DiskBackend::prune_path(&place).unwrap();
        assert_eq!(std::fs::read_dir(&prune_area).unwrap().count(), 0, "killed at {at}: the prune area is empty");
        let freeing = DiskBackend::freeing_path(&place).unwrap();
        let left = std::fs::read_dir(&freeing).unwrap().count();
        // The message, and the look at who holds the entries, are made only when the assertion fails.
        assert_eq!(left, 0, "killed at {at}: everything set aside is freed: {reports:?}\n{}", who_holds(&freeing));
        assert_eq!(s.read(copy, "mine.txt").as_deref(), Some("edit"), "killed at {at}");
        assert_eq!(s.change_file("mine.txt").as_deref(), Some("edit"), "killed at {at}");
        s.assert_no_leak(copy);
    };
    let killed = kill_everywhere("prune", prepare, finish);
    let expected = [
        "prune.Look",
        "prune.Move",
        "prune.Fence",
        "prune.Capture",
        "prune.Commit",
        "prune.Remove",
        "prune.RemoveRoot",
        "prune.Clear",
        points::PRUNE_SCANNED,
        points::PRUNE_MOVED,
        points::PRUNE_ASIDE_RECORDED,
        points::PRUNE_SET_ASIDE,
        points::PRUNE_RMDIR,
        points::PRUNE_ROOT,
        "history.publish",
    ];
    assert_passed(&killed, &expected);
}

#[test]
fn a_prune_killed_anywhere_while_it_frees_what_was_set_aside_is_finished_by_the_next() {
    let prepare = |s: &mut Scratch| {
        let copy = s.copy_with_a_file();
        s.move_change("2");
        assert!(s.lanes().update(copy).unwrap().published);
        let report = prune(&mut s.history, &mut s.backend, copy, PruneOptions::default()).unwrap();
        let freeing = DiskBackend::freeing_path(&s.lane(copy).place).unwrap();
        let set_aside = std::fs::read_dir(&freeing).unwrap().count();
        assert_ne!(set_aside, 0, "the first run set files aside: {report:?}\n{}", who_holds(&freeing));
        copy
    };
    let finish = |s: &mut Scratch, copy: CopyId, at: &str| {
        let place = s.lane(copy).place;
        let report = prune(&mut s.history, &mut s.backend, copy, PruneOptions::default()).unwrap();
        assert_eq!(report.set_aside.broken, Vec::<String>::new(), "killed at {at}");
        assert_eq!(report.set_aside.backups, vec![], "killed at {at}: nothing moved since it was saved");
        let freeing = DiskBackend::freeing_path(&place).unwrap();
        assert_eq!(std::fs::read_dir(&freeing).unwrap().count(), 0, "killed at {at}: everything set aside is freed");
        assert_eq!(s.change_file("mine.txt").as_deref(), Some("edit"), "killed at {at}");
        s.assert_no_leak(copy);
    };
    let killed = kill_everywhere("prune", prepare, finish);
    let expected = [points::PRUNE_LEASED, points::PRUNE_FREED, points::PRUNE_RECORD_REWRITTEN];
    assert_passed(&killed, &expected);
}
