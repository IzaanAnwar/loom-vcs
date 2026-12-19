use super::*;
use crate::lanes::decide::prune::State as PruneState;
use crate::lanes::ids::{ChangeId, TreeId};
use crate::lanes::lane::{BackendKind, Gen};
use crate::lanes::trie::MemoryNodes;

fn binding(n: u64) -> Binding {
    Binding { backend: BackendKind::Memory, version: 1, bytes: n.to_be_bytes().into() }
}

fn lane(id: u64, name: &str, state: LaneState) -> Lane {
    Lane {
        id: CopyId(id),
        name_key: NameKey::of(name).unwrap(),
        place: binding(id),
        state,
        change: ChangeId::new(&[1; 16]).unwrap(),
        live: None,
        pending: None,
    }
}

fn retired(generation: u64) -> Retired {
    let seen = TreeId::new(&[2; 20]).unwrap();
    Retired {
        generation: Gen { id: GenId(generation), binding: binding(generation), seen: seen.clone() },
        slot: GenId(generation + 1),
        change: Some(ChangeId::new(&[1; 16]).unwrap()),
        prune: PruneState::Retired,
        last_capture: seen,
    }
}

#[test]
fn a_lane_reads_back_and_holds_its_name() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    let a = lane(1, "Feature", LaneState::Active);
    root.put_lane(&mut nodes, &a).unwrap();
    assert_eq!(root.lane(&nodes, CopyId(1)).unwrap(), Some(a));
    assert_eq!(root.copy_named(&nodes, &NameKey::of("FEATURE").unwrap()).unwrap(), Some(CopyId(1)));
    assert_eq!(root.lane(&nodes, CopyId(2)).unwrap(), None);
}

#[test]
fn a_second_copy_with_a_name_a_volume_would_confuse_is_refused() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    root.put_lane(&mut nodes, &lane(1, "Feature", LaneState::Reserved)).unwrap();
    let err = root.put_lane(&mut nodes, &lane(2, "feature", LaneState::Reserved)).unwrap_err();
    assert!(err.to_string().contains("already has the name"), "{err}");
}

#[test]
fn archiving_frees_the_name_for_a_new_copy() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    root.put_lane(&mut nodes, &lane(1, "a", LaneState::Active)).unwrap();
    root.put_lane(&mut nodes, &lane(1, "a", LaneState::Archived)).unwrap();
    root.put_lane(&mut nodes, &lane(2, "A", LaneState::Reserved)).unwrap();
    assert_eq!(root.copy_named(&nodes, &NameKey::of("a").unwrap()).unwrap(), Some(CopyId(2)));
    root.put_lane(&mut nodes, &lane(1, "a", LaneState::Archived)).unwrap();
    assert_eq!(root.copy_named(&nodes, &NameKey::of("a").unwrap()).unwrap(), Some(CopyId(2)));
}

/// A name freed by an archive keeps every copy archived under it, oldest first, whether or not a new copy took it;
/// archiving a copy again adds nothing.
#[test]
fn an_archived_copy_is_found_by_its_name_after_the_name_is_reused() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    let key = NameKey::of("a").unwrap();
    assert!(root.archived_named(&nodes, &key).unwrap().is_empty());
    root.put_lane(&mut nodes, &lane(1, "a", LaneState::Active)).unwrap();
    assert!(root.archived_named(&nodes, &key).unwrap().is_empty(), "a live copy is not archived");
    root.put_lane(&mut nodes, &lane(1, "a", LaneState::Archived)).unwrap();
    root.put_lane(&mut nodes, &lane(2, "A", LaneState::Active)).unwrap();
    root.put_lane(&mut nodes, &lane(2, "A", LaneState::Archived)).unwrap();
    root.put_lane(&mut nodes, &lane(1, "a", LaneState::Archived)).unwrap();
    assert_eq!(root.archived_named(&nodes, &key).unwrap(), [CopyId(1), CopyId(2)]);
    assert!(root.archived_named(&nodes, &NameKey::of("b").unwrap()).unwrap().is_empty());
}

#[test]
fn a_copy_name_never_changes() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    root.put_lane(&mut nodes, &lane(1, "a", LaneState::Active)).unwrap();
    assert!(root.put_lane(&mut nodes, &lane(1, "b", LaneState::Active)).is_err());
}

fn ids(nodes: &MemoryNodes, root: &LaneRoot, copy: u64) -> Vec<u64> {
    root.retired(nodes, CopyId(copy)).unwrap().iter().map(|r| r.generation.id.0).collect()
}

#[test]
fn retired_generations_are_kept_per_copy_oldest_first() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    for generation in [5, 2, 9] {
        root.put_retired(&mut nodes, CopyId(1), &retired(generation)).unwrap();
    }
    root.put_retired(&mut nodes, CopyId(2), &retired(4)).unwrap();
    assert_eq!(ids(&nodes, &root, 1), [2, 5, 9]);
    root.remove_retired(&mut nodes, CopyId(1), GenId(5)).unwrap();
    assert_eq!(ids(&nodes, &root, 1), [2, 9]);
    assert_eq!(ids(&nodes, &root, 2), [4]);
}

/// The slot index answers what a slot holds in one lookup, moves with each record, and refuses a second generation in
/// a slot another already holds.
#[test]
fn each_slot_holds_at_most_one_retired_generation() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    let first = retired(1);
    root.put_retired(&mut nodes, CopyId(1), &first).unwrap();
    assert_eq!(root.retired_in_slot(&nodes, CopyId(1), first.slot).unwrap(), Some(first.clone()));
    assert_eq!(root.retired_in_slot(&nodes, CopyId(2), first.slot).unwrap(), None);
    root.put_retired(&mut nodes, CopyId(1), &first).unwrap();

    let mut other = retired(7);
    other.slot = first.slot;
    let err = root.put_retired(&mut nodes, CopyId(1), &other).unwrap_err();
    assert!(err.to_string().contains("holds retired generation 1"), "{err}");
    root.put_retired(&mut nodes, CopyId(2), &other).unwrap();

    root.remove_retired(&mut nodes, CopyId(1), first.generation.id).unwrap();
    assert_eq!(root.retired_in_slot(&nodes, CopyId(1), first.slot).unwrap(), None);
    root.put_retired(&mut nodes, CopyId(1), &other).unwrap();
    assert_eq!(root.retired_in_slot(&nodes, CopyId(1), first.slot).unwrap(), Some(other));
}

/// A record names its slot, and the index names the record back: a generation that changes slot leaves its old slot
/// free, so whatever the index answers for a slot is the generation whose record is in it.
#[test]
fn a_generation_that_changes_slot_frees_the_old_one() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    let first = retired(1);
    root.put_retired(&mut nodes, CopyId(1), &first).unwrap();
    let moved = Retired { slot: GenId(first.slot.0 + 100), ..first.clone() };
    root.put_retired(&mut nodes, CopyId(1), &moved).unwrap();
    assert_eq!(root.retired_in_slot(&nodes, CopyId(1), first.slot).unwrap(), None);
    assert_eq!(root.retired_in_slot(&nodes, CopyId(1), moved.slot).unwrap(), Some(moved));

    let mut other = retired(7);
    other.slot = first.slot;
    root.put_retired(&mut nodes, CopyId(1), &other).unwrap();
    assert_eq!(root.retired_in_slot(&nodes, CopyId(1), first.slot).unwrap(), Some(other));
}

#[test]
fn removing_the_last_retired_generation_leaves_no_trace() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    let empty = root;
    root.put_retired(&mut nodes, CopyId(1), &retired(1)).unwrap();
    root.remove_retired(&mut nodes, CopyId(1), GenId(1)).unwrap();
    assert_eq!(root, empty);
}

#[test]
fn foreign_entries_keep_the_order_they_were_found_in_and_are_recorded_once() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    for n in [30, 10, 20] {
        root.add_foreign(&mut nodes, CopyId(1), &binding(n)).unwrap();
    }
    assert_eq!(root.foreign(&nodes, CopyId(1)).unwrap(), [binding(30), binding(10), binding(20)]);
    assert!(!root.add_foreign(&mut nodes, CopyId(1), &binding(10)).unwrap(), "recorded once");
    assert_eq!(root.foreign(&nodes, CopyId(1)).unwrap(), [binding(30), binding(10), binding(20)]);
    assert!(root.is_foreign(&nodes, CopyId(1), &binding(20)).unwrap());
    assert!(!root.is_foreign(&nodes, CopyId(1), &binding(40)).unwrap());
    assert!(!root.is_foreign(&nodes, CopyId(2), &binding(20)).unwrap());
}

/// A sweep asks whether each changed entry is recorded already: that costs the same for 1 recorded entry as for
/// 1,000.
#[test]
fn a_foreign_lookup_costs_the_same_however_many_are_recorded() {
    let reads = |recorded: u64| {
        let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
        for n in 0..recorded {
            root.add_foreign(&mut nodes, CopyId(1), &binding(n)).unwrap();
        }
        let before = nodes.reads();
        assert!(root.is_foreign(&nodes, CopyId(1), &binding(0)).unwrap());
        nodes.reads() - before
    };
    let (one, thousand) = (reads(1), reads(1_000));
    assert!(thousand <= one + 4, "1 recorded: {one} node reads; 1,000 recorded: {thousand}");
}

#[test]
fn the_root_reads_back_as_written() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    root.put_lane(&mut nodes, &lane(1, "a", LaneState::Active)).unwrap();
    root.put_retired(&mut nodes, CopyId(1), &retired(1)).unwrap();
    root.put_lane(&mut nodes, &lane(2, "b", LaneState::Archived)).unwrap();
    root.allocate();
    assert_eq!(LaneRoot::decode(&root.encode().unwrap()).unwrap(), root);
}

/// A save rewrites its own lane's path and nothing else: other lanes and every copy's retired generations are in
/// tries it does not touch. So its cost at 10,000 lanes, one of them with 1,000 retired generations, is the cost of
/// one trie path of 10,000 entries.
#[test]
fn a_lane_save_costs_the_same_however_many_lanes_and_retired_generations_exist() {
    let save_cost = |lanes: u64, retired_of_one: u64| {
        let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
        for id in 0..lanes {
            root.put_lane(&mut nodes, &lane(id, &format!("copy-{id}"), LaneState::Active)).unwrap();
        }
        for generation in 0..retired_of_one {
            root.put_retired(&mut nodes, CopyId(0), &retired(generation)).unwrap();
        }
        let before = nodes.bytes_written();
        let mut saved = lane(lanes / 2, &format!("copy-{}", lanes / 2), LaneState::Active);
        saved.change = ChangeId::new(&[9; 16]).unwrap();
        root.put_lane(&mut nodes, &saved).unwrap();
        nodes.bytes_written() - before
    };
    let (small, large) = (save_cost(100, 0), save_cost(10_000, 1_000));
    assert!(large <= 2 * small, "100 lanes: {small} bytes; 10,000 lanes and 1,000 retired: {large} bytes");
    assert!(large <= 4_096, "a save wrote {large} bytes");
}

/// Deduplication makes a rewritten node cost no bytes, so this counts writes: a save of a lane that already holds its
/// name must write only the nodes its new record needs.
#[test]
fn saving_a_lane_that_holds_its_name_rewrites_nothing() {
    let (mut nodes, mut root) = (MemoryNodes::default(), LaneRoot::default());
    for id in 0..100 {
        root.put_lane(&mut nodes, &lane(id, &format!("copy-{id}"), LaneState::Active)).unwrap();
    }
    let (writes, stored) = (nodes.writes(), nodes.len());
    let mut saved = lane(50, "copy-50", LaneState::Active);
    saved.change = ChangeId::new(&[9; 16]).unwrap();
    root.put_lane(&mut nodes, &saved).unwrap();
    let rewritten = nodes.writes() - writes - (nodes.len() - stored) as u64;
    assert_eq!(rewritten, 0, "the save wrote {rewritten} nodes that were already stored");
    assert_eq!(root.copy_named(&nodes, &saved.name_key).unwrap(), Some(CopyId(50)));
}
