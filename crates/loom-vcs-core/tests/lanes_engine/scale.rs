//! A store at scale: what one update costs must follow what it touches, not how many copies, changes or files the
//! store holds, and a file of any size passes through a copy whole.
//!
//! Costs are counted, not timed: node reads, node writes, new bytes and tree edits each bound a different waste.
//! Deduplication makes a rewritten node free in bytes, so reads and writes catch work that new bytes alone hide. The
//! backend's visits count the area entries and generations it looked at, which store counts do not see.

use loom_vcs_core::lanes::engine::{Disposition, PruneOptions, prune};
use loom_vcs_core::lanes::history::{ChangeTree, File, History};
use loom_vcs_core::lanes::ids::{ChangeId, GenId};
use loom_vcs_core::lanes::memory::{Costs, tree_from};

use super::fixture::{MemoryStore, Store, TestHistory};

/// What one update of one copy may write: a few paths through the lane tries and a few tree edits.
const UPDATE_BYTES: u64 = 96 * 1024;
/// Larger than one field of the lane format, which bounds a trie's keys and values.
const LARGE_FILE: usize = 70_000;

struct Population {
    files: usize,
    /// Other copies, each following a change of its own with a tree of its own.
    copies: usize,
    /// Retired generations of the updated copy.
    retired: usize,
    /// Entries another process put in the updated copy's area, recorded as foreign.
    foreign: usize,
    /// Other copies made and written into, whose writes no operation has saved yet.
    written: usize,
}

/// A slot number no build reaches in these tests.
const PLANTED_FROM: u64 = 1 << 40;

/// What one update of one copy costs in a store of `population`, and the backend's visits.
fn cost_of_one_update(population: &Population) -> (Costs, u64) {
    let mut store = MemoryStore::with(&[]);
    let file = |n: usize| (format!("src/{:03}/{n}.rs", n % 997), File::normal(&b"fn main() {}"[..]));
    let base = tree_from(store.history.nodes_mut(), (0..population.files).map(file).collect()).unwrap();
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::One(base.clone()));

    for n in 0..population.copies {
        let other = ChangeId::new(format!("c{n}").as_bytes()).unwrap();
        let edit = [(format!("src/{n}.rs"), Some(File::normal(format!("copy {n}").into_bytes())))];
        let tree = store.history.trees_mut().edit(&base, &edit).unwrap();
        store.history.set_change(&other, ChangeTree::One(tree));
        store.lanes().reserve(&format!("copy-{n}"), &other).unwrap();
    }
    for n in 0..population.written {
        let other = store.create(&format!("written-{n}"));
        store.write(other, "src/003/3.rs", &format!("written {n}"));
    }
    let busy = store.create("busy");
    let place = store.lane(busy).place;
    for n in 0..population.foreign as u64 {
        store.outside.plant_slot(&place, GenId(PLANTED_FROM + n), &[("theirs.txt", b"theirs")]).unwrap();
    }
    for n in 0..population.retired {
        store.write(busy, "src/000/0.rs", &format!("edit {n}"));
        store.edit_change("UPSTREAM", &format!("upstream {n}"));
        assert!(store.lanes().update(busy).unwrap().published);
    }
    assert_eq!(store.retired(busy).len(), population.retired);
    prune_written_generations(&mut store, population.retired);

    store.write(busy, "src/001/1.rs", "one more edit");
    store.edit_change("UPSTREAM", "last");
    assert_eq!(
        store.history.head().unwrap().lanes.foreign(store.history.nodes(), busy).unwrap().len(),
        population.foreign
    );
    let (before, visits) = (store.history.costs(), store.backend.visits());
    assert!(store.lanes().update(busy).unwrap().published);
    (store.history.costs().since(before), store.backend.visits() - visits)
}

/// Retires `count` generations of a copy of their own, writes into each after it retired, and prunes them all: what a
/// prune freed is never looked at again, however much was written into it.
fn prune_written_generations(store: &mut MemoryStore, count: usize) {
    let pruned = store.create("pruned");
    for n in 0..count {
        store.write(pruned, "src/002/2.rs", &format!("pruned {n}"));
        store.edit_change("UPSTREAM", &format!("before pruned {n}"));
        assert!(store.lanes().update(pruned).unwrap().published);
    }
    for retired in store.retired(pruned) {
        store.outside.write(&retired.generation.binding, "late.txt", Some(b"late")).unwrap();
    }
    let report = prune(&mut store.history, &mut store.backend, pruned, PruneOptions::default()).unwrap();
    assert!(report.generations.iter().all(|g| g.disposition == Disposition::Freed), "{report:?}");
    assert!(store.retired(pruned).is_empty());
}

/// A store a thousand times larger in files, copies and changes, and a copy with a hundred times the retired
/// generations, beside another copy with as many generations pruned. Every trie lookup is a hash path, which a thousand
/// times the entries lengthens by log16(1000), about 2.5 levels; three times the small store's reads and writes leaves
/// room for that and for nothing that grows with the store. An update captures only the retired generations written
/// since the last one, and its sweep looks only at what changed in the area: the same entries with 3 or 300 retired
/// generations, with 3 or 300 pruned after being written, with 0 or 1,000 foreign ones, and beside 0 or 100 other
/// copies written into. Counted on the memory history, the reference cost model; a real store's costs are measured
/// by its benchmark.
#[test]
fn an_update_costs_the_same_in_a_store_a_thousand_times_larger() {
    let small_population = Population { files: 1_000, copies: 10, retired: 3, foreign: 0, written: 0 };
    let (small, small_visits) = cost_of_one_update(&small_population);
    let large_population = Population { files: 1_000_000, copies: 10_000, retired: 300, foreign: 1_000, written: 100 };
    let (large, large_visits) = cost_of_one_update(&large_population);
    println!("one update, 1k files and 10 copies: {small:?}; 1M files and 10k copies: {large:?}");
    println!("backend visits: {small_visits} then {large_visits}");
    assert_eq!(large_visits, small_visits, "the backend looked at what changed, not at what the area holds");
    assert_eq!(large.tree_edits, small.tree_edits, "captures and merges do not depend on the store");
    assert!(large.node_reads <= 3 * small.node_reads, "reads: {small:?} then {large:?}");
    assert!(large.node_writes <= 3 * small.node_writes, "writes: {small:?} then {large:?}");
    assert!(large.new_bytes <= UPDATE_BYTES, "{} new bytes", large.new_bytes);
}

fn a_file_larger_than_a_lane_field_is_captured_published_and_read_back<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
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

crate::on_both_histories!(a_file_larger_than_a_lane_field_is_captured_published_and_read_back);
