//! Across a power cut, a path a hook appended to a save journal is never lost silently. After the cut it is
//! still open, or the journal reads as `Unknown` and the next save walks the copy.
//!
//! The power model keeps only what an `order` or a `barrier` made durable, as macOS does with a plain `fsync`, which is
//! all a journal entry gets. Where the boot is named the journal holds by it: the cut starts a new boot, in which the
//! journal is read. Where no boot is named it holds by what it flushed, read again in the same unnamed boot.

#![cfg(feature = "test-fault")]

mod common;

use std::path::Path;
use std::process::Command;

use common::power::{UNFLUSHED, power_cut, tree_under};
use loom_vcs_core::lanes::dirty::{Dirty, Touched};
use loom_vcs_core::lanes::ids::GenId;
use loom_vcs_core::lanes::journal::{FileJournal, Journal as _};

/// Runs one journal action on the journal in `dir` in a child process, logging its flushes to `log`.
fn child(dir: &Path, log: &Path, action: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
        .args(["git", &dir.display().to_string(), "-", "-"])
        .args(action)
        .env("LOOM_VCS_FLUSH_LOG", log)
        .output()
        .expect("running the child");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Runs `steps` in children, cuts the power, and checks what the journal reads. With `boot`, every step and the read
/// after the cut name that boot; without, the steps run in the machine's and the read in another.
fn after_a_power_cut(boot: Option<&str>, steps: &[&[&str]]) {
    for left in UNFLUSHED {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("copy");
        std::fs::create_dir(&dir).unwrap();
        match boot {
            Some(boot) => FileJournal::in_boot(&dir, boot.as_bytes()).made().map(drop).unwrap(),
            None => FileJournal::make(&dir).map(drop).unwrap(),
        }
        let before = tree_under(root.path());
        let log = root.path().with_extension("flush-log");
        let _ = std::fs::remove_file(&log);
        let mut through = String::new();
        for step in steps {
            if let ["remove", name] = step {
                std::fs::remove_file(dir.join(name)).unwrap();
                continue;
            }
            let mut step: Vec<&str> =
                step.iter().map(|arg| if *arg == "<through>" { through.as_str() } else { arg }).collect();
            let opens = step == ["journal-open"];
            step.extend(boot);
            let out = child(&dir, &log, &step);
            if opens {
                through = out;
            }
        }
        power_cut(root.path(), &before, &log, *left);
        let open = FileJournal::in_boot(&dir, boot.unwrap_or("the boot after the cut").as_bytes()).open().unwrap();
        let appended = Dirty::Paths([Touched { generation: GenId(1), path: "b.txt".into() }].into());
        assert!(open.dirty.covers(&appended), "{left:?}: the path appended last is lost: {open:?}");
        let _ = std::fs::remove_file(&log);
    }
}

const BETWEEN_READ_AND_CLEAR: &[&[&str]] =
    &[&["journal-append", "a.txt"], &["journal-open"], &["journal-append", "b.txt"], &["journal-clear", "<through>"]];
const AFTER_CLEAR: &[&[&str]] =
    &[&["journal-append", "a.txt"], &["journal-open"], &["journal-clear", "<through>"], &["journal-append", "b.txt"]];
/// What a hook that gave up leaves, then a save's reset, an append and its clear.
const AFTER_A_RESET: &[&[&str]] =
    &[&["remove", "journal.ok"], &["journal-open"], &["journal-append", "b.txt"], &["journal-clear", "<through>"]];

#[test]
fn an_append_between_a_saves_read_and_its_clear_survives_a_power_cut() {
    after_a_power_cut(None, BETWEEN_READ_AND_CLEAR);
}

#[test]
fn an_append_after_a_clear_survives_a_power_cut() {
    after_a_power_cut(None, AFTER_CLEAR);
}

/// Where no boot is named, each write the journal relies on is flushed: what a hook appended survives the cut in the
/// same unnamed boot, after a save's reset too.
#[test]
fn where_no_boot_is_named_every_append_survives_a_power_cut() {
    for steps in [BETWEEN_READ_AND_CLEAR, AFTER_CLEAR, AFTER_A_RESET] {
        after_a_power_cut(Some(""), steps);
    }
}

/// Where no boot is named, one append flushes the journal file once and its directory once: the names it went through
/// may be a reset's that was never flushed. Where the boot is named, it flushes nothing.
#[test]
fn where_no_boot_is_named_one_append_flushes_its_journal_and_its_directory_once() {
    for (boot, flushes) in [("", 1), ("a boot", 0)] {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("copy");
        std::fs::create_dir(&dir).unwrap();
        FileJournal::in_boot(&dir, boot.as_bytes()).made().map(drop).unwrap();
        let log = root.path().join("flush-log");
        child(&dir, &log, &["journal-append", "a.txt", boot]);
        let lines = std::fs::read_to_string(&log).unwrap_or_default();
        let count = |kind: &str, path: &Path| {
            let path = path.display().to_string();
            lines.lines().filter(|line| line.split('\t').take(2).eq([kind, path.as_str()])).count()
        };
        assert_eq!(count("file", &dir.join("journal")), flushes, "boot {boot:?}, the journal file: {lines}");
        assert_eq!(count("dir", &dir), flushes, "boot {boot:?}, its directory: {lines}");
    }
}
