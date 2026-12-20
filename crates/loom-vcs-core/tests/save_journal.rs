//! Test 26 across a power cut: a path a hook appended to a save journal is never lost silently. After the cut it is
//! still open, or the journal reads as `Unknown` and the next save walks the copy.
//!
//! The power model keeps only what an `order` or a `barrier` made durable, as macOS does with a plain `fsync`, which is
//! all a journal entry gets. There the journal holds by the boot it names: the cut starts a new boot, in which the
//! journal is read.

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

/// Runs `steps` in children, cuts the power, and checks what the journal reads.
fn after_a_power_cut(steps: &[&[&str]]) {
    for left in UNFLUSHED {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("copy");
        std::fs::create_dir(&dir).unwrap();
        FileJournal::make(&dir).unwrap();
        let before = tree_under(root.path());
        let log = root.path().with_extension("flush-log");
        let _ = std::fs::remove_file(&log);
        let mut through = String::new();
        for step in steps {
            let step: Vec<&str> =
                step.iter().map(|arg| if *arg == "<through>" { through.as_str() } else { arg }).collect();
            let out = child(&dir, &log, &step);
            if step == ["journal-open"] {
                through = out;
            }
        }
        power_cut(root.path(), &before, &log, *left);
        let open = FileJournal::in_boot(&dir, b"the boot after the cut").open().unwrap();
        let appended = Dirty::Paths([Touched { generation: GenId(1), path: "b.txt".into() }].into());
        assert!(open.dirty.covers(&appended), "{left:?}: the path appended last is lost: {open:?}");
        let _ = std::fs::remove_file(&log);
    }
}

#[test]
fn an_append_between_a_saves_read_and_its_clear_survives_a_power_cut() {
    after_a_power_cut(&[
        &["journal-append", "a.txt"],
        &["journal-open"],
        &["journal-append", "b.txt"],
        &["journal-clear", "<through>"],
    ]);
}

#[test]
fn an_append_after_a_clear_survives_a_power_cut() {
    after_a_power_cut(&[
        &["journal-append", "a.txt"],
        &["journal-open"],
        &["journal-clear", "<through>"],
        &["journal-append", "b.txt"],
    ]);
}
