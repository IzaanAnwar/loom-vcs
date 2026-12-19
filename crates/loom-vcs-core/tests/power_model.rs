//! The power-cut model the crash tests run against, checked on its own: it leaves only states a real disk can leave,
//! and every state a disk may leave that loses what was not fenced.

#![cfg(feature = "test-fault")]

#[path = "common/power.rs"]
#[allow(dead_code)]
mod power;

use std::path::Path;

use loom_vcs_core::fault::{Flushed, journal_line};
use loom_vcs_fixtures::{scratch, write};
use power::{Unflushed, power_cut, tree_under};

fn journal(log: &Path, kind: Flushed, path: &Path) {
    let mut lines = std::fs::read_to_string(log).unwrap_or_default();
    lines.push_str(&journal_line(kind, path));
    std::fs::write(log, lines).unwrap();
}

/// What a new file in the store holds after a cut, when its content and its directory were flushed, then fenced by
/// `fence` or by nothing.
fn new_file_after_a_cut(fence: Option<Flushed>, unflushed: Unflushed) -> Option<String> {
    let (dir, log) = (scratch(), scratch());
    let (root, log) = (dir.path(), log.path().join("journal"));
    std::fs::create_dir(root.join("store")).unwrap();
    let before = tree_under(root);
    write(root, "store/f", "data");
    journal(&log, Flushed::File, &root.join("store/f"));
    journal(&log, Flushed::Dir, &root.join("store"));
    if let Some(fence) = fence {
        journal(&log, fence, &root.join("store"));
    }
    power_cut(root, &before, &log, unflushed);
    std::fs::read_to_string(root.join("store/f")).ok()
}

#[test]
fn an_order_fences_the_directory_entries_flushed_before_it() {
    for unflushed in [Unflushed::Gone, Unflushed::Reordered] {
        for fence in [Flushed::Order, Flushed::Barrier] {
            assert_eq!(
                new_file_after_a_cut(Some(fence), unflushed).as_deref(),
                Some("data"),
                "{fence:?}, {unflushed:?}"
            );
        }
        assert_eq!(new_file_after_a_cut(None, unflushed), None, "nothing fenced the name, {unflushed:?}");
    }
}

