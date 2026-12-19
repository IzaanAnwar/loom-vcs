use super::*;
use crate::engine::model::{Identity, StoreOptions};
use crate::engine::store::BackendKind;
use crate::network::Network;

fn opts() -> StoreOptions {
    StoreOptions {
        identity: Identity { name: "T".into(), email: "t@example.com".into() },
        fixed_time: Some("2026-01-02T03:04:05Z".into()),
        id_seed: None,
        keep: Default::default(),
        signer: None,
        network: Network::isolated(),
    }
}

fn history() -> (tempfile::TempDir, JjHistory) {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo::init(&dir.path().join("store"), BackendKind::Git, &opts()).unwrap();
    (dir, JjHistory::new(repo))
}

fn count(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| entries.count())
}

/// Publishes the lanes with one more number handed out.
fn allocate(history: &mut JjHistory, base: &Head) -> Result<Published> {
    let mut lanes = base.lanes;
    lanes.allocate();
    history.publish(base, Edit { lanes, carries: vec![], backups: vec![] })
}

#[test]
fn a_records_only_write_adds_no_operation_and_reads_back_from_a_new_handle() {
    let (dir, mut history) = history();
    let operations = history.repo().root().join("repo/op_store/operations");
    let (ops, op) = (count(&operations), history.repo().git_store().head().unwrap().op);
    let base = history.head().unwrap();
    let Published::Done(head) = allocate(&mut history, &base).unwrap() else { panic!("moved") };
    assert_ne!(head.op, base.op);
    assert_eq!(count(&operations), ops, "no operation file");
    assert_eq!(history.repo().git_store().head().unwrap().op, op, "the head keeps its operation");
    let reopened = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap());
    assert_eq!(reopened.head().unwrap(), *head);
}

/// A writer that read an older head rebuilds: its write names nothing, and nothing it put down is placed.
#[test]
fn a_write_on_a_head_another_write_replaced_is_moved_and_places_nothing() {
    let (dir, mut history) = history();
    let mut other = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap());
    let base = history.head().unwrap();
    let Published::Done(won) = allocate(&mut other, &base).unwrap() else { panic!("moved") };
    let nodes = history.repo().root().join("records/nodes");
    let placed = walk_count(&nodes);
    assert_eq!(allocate(&mut history, &base).unwrap(), Published::Moved);
    assert_eq!(walk_count(&nodes), placed);
    assert_eq!(history.head().unwrap(), *won);
    assert!(matches!(allocate(&mut history, &won).unwrap(), Published::Done(_)));
}

fn walk_count(dir: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries.flatten().map(|e| if e.path().is_dir() { walk_count(&e.path()) } else { 1 }).sum()
}
