use std::cell::Cell;
use std::collections::HashSet;

use super::*;
use crate::engine::model::{Identity, StoreOptions};
use crate::engine::store::BackendKind;
use crate::engine::store_git::sweep::STEP;
use crate::lanes::engine::Lanes;
use crate::lanes::ids::CopyId;
use crate::lanes::lane::{BackendKind as LaneBackend, Binding, Lane, LaneState};
use crate::lanes::lane_store::LaneRoot;
use crate::lanes::memory::MemoryBackend;
use crate::lanes::name_key::NameKey;
use crate::lanes::records;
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

const LANES: u64 = 40;

fn lane(id: CopyId, state: LaneState) -> Lane {
    Lane {
        id,
        name_key: NameKey::of(&format!("c{id}")).unwrap(),
        place: Binding { backend: LaneBackend::Memory, version: 1, bytes: id.0.to_be_bytes().into() },
        state,
        change: ChangeId::new(&[1; 16]).unwrap(),
        live: None,
        pending: None,
    }
}

/// Publishes `edit` on the head, again on the new head each time another write came first.
fn save(history: &mut JjHistory, edit: impl Fn(&mut LaneRoot, &mut dyn NodeStore)) -> Head {
    loop {
        let base = history.head().unwrap();
        let mut lanes = base.lanes;
        edit(&mut lanes, history.nodes_mut());
        if let Published::Done(head) = history.publish(&base, Edit { lanes, carries: vec![], backups: vec![] }).unwrap()
        {
            return *head;
        }
    }
}

/// Puts copies 1 to `count` in `state`, each new one taking a number, so the store never hands those out again: the
/// lanes and names tries.
fn put_lanes(history: &mut JjHistory, count: u64, state: LaneState) -> Head {
    save(history, |lanes, nodes| {
        for copy in 1..=count {
            if lanes.lane(nodes, CopyId(copy)).unwrap().is_none() {
                lanes.allocate();
            }
            lanes.put_lane(nodes, &lane(CopyId(copy), state)).unwrap();
        }
    })
}

/// The states of the lanes a new handle reads at the head, so nothing in memory stands in for the disk.
fn states(root: &std::path::Path, count: u64) -> Vec<LaneState> {
    let fresh = JjHistory::new(Repo::open(root, &opts()).unwrap());
    let head = fresh.head().unwrap();
    (1..=count).map(|copy| head.lanes.lane(fresh.nodes(), CopyId(copy)).unwrap().unwrap().state).collect()
}

/// Writes that each leave one node no head names: the records' top node.
fn churn(history: &mut JjHistory, writes: usize) {
    for _ in 0..writes {
        save(history, |lanes, _| {
            lanes.allocate();
        });
    }
}

/// Every node the head names, read through a new handle, so nothing in memory stands in for the disk.
fn named_nodes_read(root: &std::path::Path) -> usize {
    let fresh = JjHistory::new(Repo::open(root, &opts()).unwrap());
    let head = fresh.repo().git_store().head().unwrap();
    let mut seen = HashSet::new();
    records::walk(fresh.nodes(), head.records, &mut seen, &|_| false, &mut |_| Ok(())).unwrap();
    seen.len()
}

fn on_disk(history: &JjHistory) -> usize {
    walk_count(&history.repo().root().join("records/nodes"))
}

#[test]
fn a_due_sweep_removes_what_no_head_names_in_bounded_steps_and_counts_what_it_left() {
    let (_dir, mut history) = history();
    put_lanes(&mut history, LANES, LaneState::Reserved);
    put_lanes(&mut history, LANES, LaneState::Active);
    churn(&mut history, STEP);
    let before = history.repo().git_store().head().unwrap();
    assert!(before.sweep_due());
    let garbage = on_disk(&history) - named_nodes_read(history.repo().root());
    let report = history.repo().sweep_if_due().unwrap();
    assert!(report.ran);
    assert_eq!(report.removed as usize, garbage);
    assert_eq!(report.steps as usize, garbage.div_ceil(STEP), "no step removes more than {STEP}");
    assert_eq!(on_disk(&history), named_nodes_read(history.repo().root()));
    let after = history.repo().git_store().head().unwrap();
    assert_eq!((after.version, after.records), (before.version, before.records), "a sweep moves no head");
    assert_eq!((after.swept_nodes as usize, after.written_since_sweep), (on_disk(&history), 0));
    assert!(!history.repo().sweep_if_due().unwrap().ran, "not due again until enough is written");
    assert_eq!(states(history.repo().root(), LANES), vec![LaneState::Active; LANES as usize]);
}

/// A write between two steps names nodes the sweep listed as unnamed, by writing the same records again: each step
/// first marks from the head it holds the lock on, so none of them goes.
#[test]
fn a_write_between_sweep_steps_that_names_a_listed_node_again_keeps_it() {
    let (dir, mut history) = history();
    let other = RefCell::new(JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap()));
    put_lanes(&mut history, LANES, LaneState::Reserved);
    put_lanes(&mut history, LANES, LaneState::Active);
    churn(&mut history, 2 * STEP);
    let steps = Cell::new(0);
    let report = history
        .repo()
        .git_store()
        .sweep(&|| {
            steps.set(steps.get() + 1);
            if steps.get() == 2 {
                put_lanes(&mut other.borrow_mut(), LANES, LaneState::Reserved);
            }
            history.repo().lock_store()
        })
        .unwrap();
    assert!(report.steps > 2, "the write landed between steps");
    assert_eq!(states(&dir.path().join("store"), LANES), vec![LaneState::Reserved; LANES as usize]);
    named_nodes_read(&dir.path().join("store"));
}

/// One sweep runs at a time: a second one started while the first runs skips, and a write landing meanwhile keeps
/// every node it names.
#[test]
fn two_sweeps_racing_a_write_run_once_and_every_named_node_stays() {
    let (dir, mut history) = history();
    let other = RefCell::new(JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap()));
    churn(&mut history, STEP);
    let second = Cell::new(None);
    history
        .repo()
        .git_store()
        .sweep(&|| {
            if second.get().is_none() {
                second.set(Some(other.borrow().repo().sweep().unwrap().ran));
                put_lanes(&mut other.borrow_mut(), LANES, LaneState::Reserved);
            }
            history.repo().lock_store()
        })
        .unwrap();
    assert_eq!(second.get(), Some(false), "the second sweep skipped");
    assert_eq!(states(&dir.path().join("store"), LANES), vec![LaneState::Reserved; LANES as usize]);
    named_nodes_read(&dir.path().join("store"));
}

/// A writer that read a head, lost its compare to a write, and then met a sweep that removed what only its head named,
/// rebuilds on the new head and places a whole write.
#[test]
fn a_write_that_lost_its_compare_rebuilds_after_a_sweep_on_what_is_named_now() {
    let (dir, mut history) = history();
    let mut other = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap());
    put_lanes(&mut history, LANES, LaneState::Reserved);
    let read = history.head().unwrap();
    put_lanes(&mut other, LANES, LaneState::Active);
    assert!(other.repo().sweep().unwrap().removed > 0);
    assert!(matches!(read.lanes.lane(history.nodes(), CopyId(1)), Err(Error::Stale(_))), "its head's nodes are gone");
    assert_eq!(allocate(&mut history, &read).unwrap(), Published::Moved);
    let head = history.head().unwrap();
    assert!(matches!(allocate(&mut history, &head).unwrap(), Published::Done(_)));
    named_nodes_read(&dir.path().join("store"));
}

/// A history whose first head read returns a head a write and a sweep have since passed, as a reader racing them sees.
struct Lagging {
    history: JjHistory,
    passed: RefCell<Option<Head>>,
}

impl History for Lagging {
    fn head(&self) -> Result<Head> {
        match self.passed.borrow_mut().take() {
            Some(passed) => Ok(passed),
            None => self.history.head(),
        }
    }
    fn change_tree(&self, at: &Head, change: &ChangeId) -> Result<ChangeTree> {
        self.history.change_tree(at, change)
    }
    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published> {
        self.history.publish(base, edit)
    }
    fn sweep_if_due(&mut self) -> Result<()> {
        Ok(())
    }
    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>> {
        self.history.lock_publisher()
    }
    fn trees(&self) -> &dyn Trees {
        self.history.trees()
    }
    fn trees_mut(&mut self) -> &mut dyn Trees {
        self.history.trees_mut()
    }
    fn nodes(&self) -> &dyn NodeStore {
        self.history.nodes()
    }
    fn nodes_mut(&mut self) -> &mut dyn NodeStore {
        self.history.nodes_mut()
    }
}

/// A reader that meets a node a sweep removed reads the new head and starts over; one that meets a node missing from
/// the head that still stands has met damage, and says so instead of reading forever.
#[test]
fn a_reader_racing_a_sweep_reads_again_and_a_node_missing_from_the_current_head_is_damage() {
    let (dir, mut history) = history();
    let passed = put_lanes(&mut history, 1, LaneState::Reserved);
    put_lanes(&mut history, 1, LaneState::Active);
    assert!(history.repo().sweep().unwrap().removed > 0);
    let mut lagging = Lagging { history, passed: RefCell::new(Some(passed.clone())) };
    let mut backend = MemoryBackend::new();
    assert_eq!(Lanes::new(&mut lagging, &mut backend).lane(CopyId(1)).unwrap().state, LaneState::Active);
    lagging.passed.replace(Some(passed));
    let change = ChangeId::new(&[1; 16]).unwrap();
    Lanes::new(&mut lagging, &mut backend).reserve("b", &change).expect("a write rebuilds on the new head");

    for shard in std::fs::read_dir(dir.path().join("store/records/nodes")).unwrap() {
        for node in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            std::fs::remove_file(node.unwrap().path()).unwrap();
        }
    }
    let fresh = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap());
    let mut lagging = Lagging { history: fresh, passed: RefCell::new(None) };
    assert!(matches!(Lanes::new(&mut lagging, &mut backend).lane(CopyId(1)), Err(Error::Stale(_))));
}

/// The commands a person or an agent runs on copies sweep when a sweep is due; a write alone, as a hook's save
/// makes, never does.
#[test]
fn commands_on_copies_run_a_due_sweep_and_a_write_alone_never_does() {
    let (_dir, mut history) = history();
    let mut backend = MemoryBackend::new();
    let change = ChangeId::new(&[1; 16]).unwrap();
    let commands: [fn(&mut Lanes, &ChangeId) -> Result<()>; 3] = [
        |lanes, _| lanes.update(CopyId(9)).map(drop),
        |lanes, _| lanes.archive(CopyId(9)).map(drop),
        |lanes, change| lanes.create("a", change).map(drop),
    ];
    for command in commands {
        churn(&mut history, 8);
        let due = on_disk(&history);
        churn(&mut history, 1);
        assert!(on_disk(&history) > due, "a write left the due sweep alone");
        let (written, before) = (history.repo().git_store().head().unwrap().written_since_sweep, on_disk(&history));
        let _ = command(&mut Lanes::new(&mut history, &mut backend), &change);
        assert!(history.repo().git_store().head().unwrap().written_since_sweep < written, "the command swept");
        assert!(on_disk(&history) < before);
    }
}
