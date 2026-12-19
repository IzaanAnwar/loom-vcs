//! A store at scale: what one update costs must follow what it touches, not how many copies, retired generations or
//! files the store holds, and a file of any size passes through a copy whole.

use loom_vcs_core::lanes::history::ChangeTree;
use loom_vcs_core::lanes::ids::{ChangeId, CopyId};
use loom_vcs_core::lanes::memory::tree_from;

use super::fixture::Store;

const FILES: usize = 1_000_000;
const COPIES: usize = 10_000;
const RETIRED: usize = 1_000;
/// What one update of one copy may write: a few paths through the lane tries and a few tree edits.
const UPDATE_BYTES: u64 = 96 * 1024;
/// Larger than one field of the lane format, which bounds a trie's keys and values.
const LARGE_FILE: usize = 70_000;

#[test]
fn an_update_costs_what_it_touches_in_a_store_of_ten_thousand_copies_over_a_million_files() {
    let mut store = Store::with(&[]);
    let files = (0..FILES).map(|n| (format!("src/{:03}/{n}.rs", n % 997), b"fn main() {}".to_vec().into())).collect();
    let base = tree_from(store.history.memory_nodes(), files).unwrap();
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::One(base));

    let mut copies: Vec<CopyId> = vec![];
    for n in 0..COPIES {
        let change = ChangeId::new(format!("c{n}").as_bytes()).unwrap();
        copies.push(store.lanes().reserve(&format!("copy-{n}"), &change).unwrap());
    }
    let busy = store.create("busy");
    for n in 0..RETIRED {
        store.write(busy, "src/000/0.rs", &format!("edit {n}"));
        store.edit_change("UPSTREAM", &format!("upstream {n}"));
        assert!(store.lanes().update(busy).unwrap().published);
    }
    assert_eq!(store.retired(busy).len(), RETIRED);

    store.write(busy, "src/001/1.rs", "one more edit");
    store.edit_change("UPSTREAM", "last");
    let before = store.history.memory_nodes().bytes_written();
    assert!(store.lanes().update(busy).unwrap().published);
    let written = store.history.memory_nodes().bytes_written() - before;
    println!("one update in {COPIES} copies, {RETIRED} retired, {FILES} files: {written} bytes written");
    assert!(written <= UPDATE_BYTES, "{written} bytes");
    assert_eq!(copies.len(), COPIES);
}

#[test]
fn a_file_larger_than_a_lane_field_is_captured_published_and_read_back() {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let large = "x".repeat(LARGE_FILE);
    store.write(copy, "large.bin", &large);
    store.move_change(&[("a.txt", "2")]);

    let report = store.lanes().update(copy).unwrap();
    assert!(report.published && report.obstruction.is_none(), "{report:?}");
    assert_eq!(store.change_file("large.bin").as_deref(), Some(large.as_str()));
    assert_eq!(store.read(copy, "large.bin").as_deref(), Some(large.as_str()));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
}
