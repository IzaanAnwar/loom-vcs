use std::cell::Cell;
use std::collections::HashSet;
use std::time::Duration;

use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;

use super::*;
use crate::engine::model::{Identity, Rev, SignFn, StoreOptions};
use crate::engine::store::{BackendKind, FsckDepth};
use crate::engine::store_git::anchor;
use crate::engine::store_git::sweep::STEP;
use crate::lanes::backend::CopyBackend as _;
use crate::lanes::dirty::{Dirty, Touched};
use crate::lanes::engine::{Lanes, Saved};
use crate::lanes::history::File;
use crate::lanes::ids::{CopyId, GenId, TreeId};
use crate::lanes::lane::{BackendKind as LaneBackend, Binding, Gen, Lane, LaneState};
use crate::lanes::lane_store::LaneRoot;
use crate::lanes::memory::MemoryBackend;
use crate::lanes::name_key::NameKey;
use crate::lanes::records;
use crate::lanes::trie::NodeId;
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
    (dir, JjHistory::new(repo, Default::default()))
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
    let reopened = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap(), Default::default());
    assert_eq!(reopened.head().unwrap(), *head);
}

/// A writer that read an older head rebuilds: its write names nothing, and nothing it put down is placed.
#[test]
fn a_write_on_a_head_another_write_replaced_is_moved_and_places_nothing() {
    let (dir, mut history) = history();
    let mut other = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap(), Default::default());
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
    let fresh = JjHistory::new(Repo::open(root, &opts()).unwrap(), Default::default());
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
    let fresh = JjHistory::new(Repo::open(root, &opts()).unwrap(), Default::default());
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

/// The sweep's last hold of the store lock, which counts what is left and installs the count, is a hold like the
/// steps': reported, even when no step ran, and it counts without listing the nodes on disk.
#[test]
fn a_sweep_reports_its_last_hold_of_the_store_lock_and_counts_what_is_left_exactly() {
    let (_dir, mut history) = history();
    put_lanes(&mut history, LANES, LaneState::Active);
    let first = history.repo().sweep().unwrap();
    assert_eq!(first.steps, 0, "nothing to remove");
    assert!(first.longest_hold > Duration::ZERO, "{first:?}");
    churn(&mut history, 3);
    let second = history.repo().sweep().unwrap();
    assert_eq!(second.left as usize, on_disk(&history));
    assert_eq!(history.repo().git_store().head().unwrap().swept_nodes as usize, on_disk(&history));
}

/// A write between two steps names nodes the sweep listed as unnamed, by writing the same records again: each step
/// first marks from the head it holds the lock on, so none of them goes.
#[test]
fn a_write_between_sweep_steps_that_names_a_listed_node_again_keeps_it() {
    let (dir, mut history) = history();
    let other =
        RefCell::new(JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap(), Default::default()));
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
    let other =
        RefCell::new(JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap(), Default::default()));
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
    let mut other = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap(), Default::default());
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
    fn holds_backup(&self, tree: &TreeId) -> Result<bool> {
        self.history.holds_backup(tree)
    }
    fn sweep_if_due(&mut self) -> Result<()> {
        Ok(())
    }
    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>> {
        self.history.lock_publisher()
    }

    fn bound_waits(&mut self, until: Option<std::time::Instant>) {
        self.history.bound_waits(until);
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
    let mut backend = MemoryBackend::over(lagging.history.trees_mut()).unwrap();
    assert_eq!(Lanes::new(&mut lagging, &mut backend).lane(CopyId(1)).unwrap().state, LaneState::Active);
    lagging.passed.replace(Some(passed));
    let change = ChangeId::new(&[1; 16]).unwrap();
    Lanes::new(&mut lagging, &mut backend).reserve("b", &change).expect("a write rebuilds on the new head");

    for shard in std::fs::read_dir(dir.path().join("store/records/nodes")).unwrap() {
        for node in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            std::fs::remove_file(node.unwrap().path()).unwrap();
        }
    }
    let fresh = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap(), Default::default());
    let mut lagging = Lagging { history: fresh, passed: RefCell::new(None) };
    assert!(matches!(Lanes::new(&mut lagging, &mut backend).lane(CopyId(1)), Err(Error::Stale(_))));
}

/// The commands a person or an agent runs on copies sweep when a sweep is due; a write alone, as a hook's save
/// makes, never does.
#[test]
fn commands_on_copies_run_a_due_sweep_and_a_write_alone_never_does() {
    let (_dir, mut history) = history();
    let mut backend = MemoryBackend::over(history.trees_mut()).unwrap();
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

/// Resolved trees and a three-sided conflict, each holding `f`, written through the history's trees.
fn written_trees(history: &mut JjHistory) -> Vec<TreeId> {
    let empty = history.trees.empty_tree().unwrap();
    let mut with = |text: &str| history.trees.edit(&empty, &[("f".into(), Some(File::normal(text.as_bytes())))]);
    let terms: Vec<TreeId> = ["side 0\n", "base\n", "side 1\n"].iter().map(|text| with(text).unwrap()).collect();
    let git: Vec<_> = terms.iter().map(|term| git_tree_of(term).unwrap()).collect();
    let store = history.repo().jj_store().clone();
    let conflict = MergedTree::new(store, Merge::from_vec(git), ConflictLabels::unlabeled());
    let conflict = history.trees.intern(&conflict).unwrap();
    terms.into_iter().chain([conflict]).collect()
}

/// Names `trees` as the live generations of as many copies.
fn name_trees(history: &mut JjHistory, trees: &[TreeId]) {
    save(history, |lanes, nodes| {
        for (at, tree) in trees.iter().enumerate() {
            let id = CopyId(at as u64 + 1);
            let live = Gen { id: GenId(1), binding: lane(id, LaneState::Active).place, seen: tree.clone() };
            lanes.put_lane(nodes, &Lane { live: Some(live), ..lane(id, LaneState::Active) }).unwrap();
        }
    });
}

fn collect_garbage(repo: &Repo) -> Result<()> {
    crate::git_cmd::run(&repo.git_dir(), ["gc", "--prune=now", "--quiet"]).map(drop)
}

/// Git's garbage collection run as `gc` runs it, with the store held alone; the history is opened again after.
fn collect_alone(history: JjHistory, root: &std::path::Path) -> JjHistory {
    drop(history);
    let alone = Repo::open_alone(root, &opts()).unwrap();
    alone.anchored(|| collect_garbage(&alone)).unwrap();
    drop(alone);
    JjHistory::new(Repo::open(root, &opts()).unwrap(), Default::default())
}

/// Git's garbage collection removes a tree no ref reaches. The anchor keeps every tree the records name, resolved or
/// conflicted with its terms, for as long as it runs, then goes; a sweep meanwhile changes none of it.
#[test]
fn trees_the_records_name_outlive_git_gc_and_a_sweep_through_the_anchor() {
    let (dir, mut history) = history();
    let trees = written_trees(&mut history);
    name_trees(&mut history, &trees);
    churn(&mut history, 4);
    history.repo().sweep().unwrap();
    let root = dir.path().join("store");
    let mut history = collect_alone(history, &root);
    let fresh = JjHistory::new(Repo::open(&root, &opts()).unwrap(), Default::default());
    for tree in &trees {
        assert!(fresh.trees().file(tree, "f").unwrap().is_some(), "{tree:?} reads after gc");
    }
    let conflicted = fresh.trees().file(&trees[3], "f").unwrap().unwrap().bytes.into_vec();
    assert!(String::from_utf8(conflicted).unwrap().contains("side 1"), "the conflict reads with its sides");
    let refs = crate::git_cmd::run(&history.repo().git_dir(), ["for-each-ref", anchor::ANCHOR_REF]).unwrap();
    assert!(refs.stdout.is_empty(), "the anchor goes once git is done");
    assert!(fresh.repo().fsck(FsckDepth::Full).unwrap().problems.is_empty());

    name_trees(&mut history, &[]);
    save(&mut history, |lanes, nodes| {
        for at in 1..=4 {
            lanes.put_lane(nodes, &lane(CopyId(at), LaneState::Active)).unwrap();
        }
    });
    drop(fresh);
    let history = collect_alone(history, &root);
    assert!(history.trees().file(&trees[0], "f").is_err(), "a tree nothing names is collected");
}

/// A full check reads every record node and every tree the records name: a node missing or altered, or a named tree
/// git no longer has, is a problem; a sample reads only the head and its top node.
#[test]
fn a_full_check_finds_a_missing_or_altered_node_and_a_named_tree_that_does_not_read() {
    let check = |history: &JjHistory, depth| history.repo().fsck(depth).unwrap().problems;
    let (_dir, mut history) = history();
    let trees = written_trees(&mut history);
    name_trees(&mut history, &trees);
    assert_eq!(check(&history, FsckDepth::Full), Vec::<String>::new());

    let nodes = history.repo().root().join("records/nodes");
    let head = history.repo().git_store().head().unwrap();
    let mut named = HashSet::new();
    records::walk(history.nodes(), head.records, &mut named, &|_| false, &mut |_| Ok(())).unwrap();
    let inner = named.iter().find(|id| Some(**id) != head.records).unwrap();
    let path = |id: &NodeId| {
        let hex = crate::lanes::ids::hex(&id.0);
        nodes.join(&hex[..2]).join(&hex[2..])
    };
    let bytes = std::fs::read(path(inner)).unwrap();
    std::fs::write(path(inner), b"altered").unwrap();
    assert!(check(&history, FsckDepth::Full).iter().any(|p| p.contains("records do not read")), "altered");
    assert_eq!(check(&history, FsckDepth::Sample), Vec::<String>::new(), "a sample reads only the top node");
    std::fs::remove_file(path(inner)).unwrap();
    assert!(check(&history, FsckDepth::Full).iter().any(|p| p.contains("records do not read")), "missing");
    std::fs::write(path(inner), bytes).unwrap();
    std::fs::remove_file(path(&head.records.unwrap())).unwrap();
    assert!(check(&history, FsckDepth::Sample).iter().any(|p| p.contains("top node")), "a missing top node");

    let (_dir, mut history) = self::history();
    let missing = TreeId::new(&[7; 20]).unwrap();
    name_trees(&mut history, &[missing]);
    let problems = check(&history, FsckDepth::Full);
    assert!(problems.iter().any(|p| p.contains("tree the records name does not read")), "{problems:?}");

    let (_dir, mut history) = self::history();
    let trees = written_trees(&mut history);
    name_trees(&mut history, &trees[..1]);
    let git_dir = history.repo().git_dir();
    let listed = crate::git_cmd::run(&git_dir, ["ls-tree", &git_tree_of(&trees[0]).unwrap().hex()]).unwrap().stdout;
    let blob = String::from_utf8(listed).unwrap().split_whitespace().nth(2).unwrap().to_string();
    std::fs::remove_file(git_dir.join("objects").join(&blob[..2]).join(&blob[2..])).unwrap();
    let problems = check(&history, FsckDepth::Full);
    assert!(problems.iter().any(|p| p.contains("does not read whole")), "a file inside it is gone: {problems:?}");
}

/// A change made in the store, as a change id lane code follows.
fn new_change(repo: &Repo, files: &[(&str, Option<&[u8]>)]) -> (ChangeId, String) {
    let root = repo.root_commit_id();
    let info =
        repo.write_change(&crate::engine::model::Rev::Commit(&root), files, "change", &Default::default()).unwrap();
    let letters = info.change_id.clone();
    (JjHistory::change_named(&letters).unwrap(), letters)
}

/// A change is named by the letters the store reports; anything else is refused.
#[test]
fn a_change_is_named_by_the_letters_the_store_reports() {
    let (_dir, history) = history();
    let (change, letters) = new_change(history.repo(), &[("a", Some(b"1"))]);
    assert_eq!(JjHistory::change_named(&letters).unwrap(), change);
    for not_letters in ["", "0123", "not a change"] {
        assert!(matches!(JjHistory::change_named(not_letters), Err(Error::Refused(_))), "{not_letters:?}");
    }
}

/// A new copy of `change` whose writer wrote `a` as `text`, not saved yet.
fn copy_writes(
    history: &mut JjHistory,
    backend: &mut MemoryBackend,
    name: &str,
    change: &ChangeId,
    text: &str,
) -> CopyId {
    let mut lanes = Lanes::new(history, backend);
    let (copy, _) = lanes.create(name, change).unwrap();
    let place = lanes.lane(copy).unwrap().place;
    backend.outside().write_at_name(&place, "a", Some(text.as_bytes())).unwrap();
    copy
}

fn update(history: &mut JjHistory, backend: &mut MemoryBackend, copy: CopyId) {
    let report = Lanes::new(history, backend).update(copy).unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
}

/// A save restacks what is above the change, and every commit it writes records who saved and carries no signature,
/// even in a store that signs: a save never waits on a signing key.
#[test]
fn a_carry_restacks_what_is_above_with_provenance_and_unsigned() {
    let dir = tempfile::tempdir().unwrap();
    let signer = SignFn(std::sync::Arc::new(|_: &[u8]| {
        Ok(b"-----BEGIN SSH SIGNATURE-----\nx\n-----END SSH SIGNATURE-----".to_vec())
    }));
    let repo =
        Repo::init(&dir.path().join("store"), BackendKind::Git, &StoreOptions { signer: Some(signer), ..opts() })
            .unwrap();
    let (change, letters) = new_change(&repo, &[("a", Some(b"0"))]);
    let below = repo.show(&Rev::Change(&letters)).unwrap().commit_id;
    let above = repo.write_change(&Rev::Commit(&below), &[("b", Some(b"b"))], "above", &Default::default()).unwrap();
    let saver: Provenance = [("loom-vcs.agent".to_string(), "saver".to_string())].into();
    let mut history = JjHistory::new(repo, saver);
    let mut backend = MemoryBackend::over(history.trees_mut()).unwrap();
    let copy = copy_writes(&mut history, &mut backend, "main", &change, "1");
    update(&mut history, &mut backend, copy);

    let repo = history.repo();
    let saved = repo.show(&Rev::Change(&letters)).unwrap();
    let restacked = repo.show(&Rev::Change(&above.change_id)).unwrap();
    assert_eq!(restacked.parent_commit_ids, vec![saved.commit_id.clone()], "what is above follows the save");
    for commit in [&saved.commit_id, &restacked.commit_id] {
        let provenance = repo.provenance(&Rev::Commit(commit)).unwrap();
        assert_eq!(provenance.get("loom-vcs.agent").map(String::as_str), Some("saver"), "{commit}");
        let head = repo.head().unwrap();
        let read = repo.resolve(&head, &Rev::Commit(commit)).unwrap();
        assert!(read.store_commit().secure_sig.is_none(), "{commit} is signed");
    }
}

/// Two copies of one change that edit one file differently leave the change one commit holding both edits as a
/// conflict, never two commits and never one edit lost.
#[test]
fn two_copies_of_one_change_that_disagree_leave_one_commit_with_a_conflict() {
    let (_dir, mut history) = history();
    let (change, letters) = new_change(history.repo(), &[("a", Some(b"base\n"))]);
    let mut backend = MemoryBackend::over(history.trees_mut()).unwrap();
    let one = copy_writes(&mut history, &mut backend, "one", &change, "one\n");
    let two = copy_writes(&mut history, &mut backend, "two", &change, "two\n");
    update(&mut history, &mut backend, one);
    update(&mut history, &mut backend, two);

    let repo = history.repo();
    assert_eq!(repo.change_commits(&letters).unwrap().len(), 1);
    assert_eq!(repo.show(&Rev::Change(&letters)).unwrap().conflicted_paths, vec!["a"]);
    let sides = repo.conflict_sides(&Rev::Change(&letters), "a").unwrap();
    for side in ["one\n", "two\n"] {
        assert!(sides.contains(&Some(side.as_bytes().to_vec())), "{side:?} is a side: {sides:?}");
    }
}

/// A conflict reaches a copy as a file with markers. What a person types inside one side is that side's edit when it
/// is saved: the change keeps the conflict, the edited side and the other side as it was.
#[test]
fn an_edit_inside_one_side_of_a_conflict_in_a_copy_is_saved_as_that_sides_edit() {
    let (_dir, mut history) = history();
    let (change, letters) = new_change(history.repo(), &[("a", Some(b"base\n"))]);
    let mut backend = MemoryBackend::over(history.trees_mut()).unwrap();
    let one = copy_writes(&mut history, &mut backend, "one", &change, "one\n");
    let two = copy_writes(&mut history, &mut backend, "two", &change, "two\n");
    update(&mut history, &mut backend, one);
    update(&mut history, &mut backend, two);

    let place = Lanes::new(&mut history, &mut backend).lane(two).unwrap().place;
    let outside = backend.outside();
    let shown = outside.read_at_name(history.trees(), &place, "a").unwrap().expect("the conflict's file");
    let shown = String::from_utf8(shown.to_vec()).unwrap();
    assert!(shown.starts_with("<<<<<<< "), "{shown}");
    outside.write_at_name(&place, "a", Some(shown.replacen("two\n", "two, edited\n", 1).as_bytes())).unwrap();
    update(&mut history, &mut backend, two);

    let repo = history.repo();
    assert_eq!(repo.show(&Rev::Change(&letters)).unwrap().conflicted_paths, vec!["a"]);
    let mut sides = repo.conflict_sides(&Rev::Change(&letters), "a").unwrap();
    sides.sort();
    assert_eq!(sides, [Some(b"one\n".to_vec()), Some(b"two, edited\n".to_vec())]);
}

/// A change another store rewrote shows both its versions here, as two commits neither of which is ours. That is no
/// bug: the change reads as divergent, no version is picked, and a capture into it is kept whole in a backup.
#[test]
fn a_change_another_store_rewrote_is_divergent_here_and_a_save_into_it_is_backed_up() {
    let dir = tempfile::tempdir().unwrap();
    let store = |name: &str, seed: u64| {
        let opts = StoreOptions { id_seed: Some(seed), ..opts() };
        Repo::init(&dir.path().join(name), BackendKind::Git, &opts).unwrap()
    };
    let (a, b) = (store("a", 1), store("b", 2));
    let (change, letters) = new_change(&a, &[("a", Some(b"0"))]);
    let send = |rev: &Rev<'_>, name: &str| {
        let bundle = dir.path().join(name);
        a.bundle_export(rev, &[], &bundle).unwrap();
        b.bundle_import(&bundle, &Default::default()).unwrap();
    };
    send(&Rev::Change(&letters), "one.bundle");
    let root = a.root_commit_id();
    let under = a.write_change(&Rev::Commit(&root), &[("u", Some(b"u"))], "under", &Default::default()).unwrap();
    a.rebase(&Rev::Change(&letters), &Rev::Commit(&under.commit_id), &Default::default()).unwrap();
    send(&Rev::Change(&letters), "two.bundle");
    assert_eq!(b.change_commits(&letters).unwrap().len(), 2);

    let mut history = JjHistory::new(b, Default::default());
    let head = history.head().unwrap();
    assert_eq!(history.change_tree(&head, &change).unwrap(), ChangeTree::Divergent);
    let base = history.trees_mut().empty_tree().unwrap();
    let captured = history.trees_mut().edit(&base, &[("s.txt".into(), Some(File::normal(b"saved".to_vec())))]).unwrap();
    let carry = Carry { change: change.clone(), base, captured: captured.clone() };
    let edit = Edit { lanes: head.lanes, carries: vec![carry], backups: vec![] };
    assert!(matches!(history.publish(&head, edit).unwrap(), Published::Done(_)));
    assert_eq!(history.backups().unwrap(), vec![captured]);
    assert_eq!(history.repo().change_commits(&letters).unwrap().len(), 2, "no version picked");
}

/// A due sweep is upkeep: it runs after the command's own work and never fails it. One that cannot run, here because
/// the caller holds the publisher lock, is reported beside the command's report, and the command's publish stands.
#[test]
fn a_sweep_that_fails_after_a_command_is_reported_and_the_command_stands() {
    let (_dir, mut history) = history();
    let (change, letters) = new_change(history.repo(), &[("a", Some(b"base\n"))]);
    let mut backend = MemoryBackend::over(history.trees_mut()).unwrap();
    let copy = copy_writes(&mut history, &mut backend, "main", &change, "edited\n");
    let held = history.lock_publisher().unwrap();
    let report = Lanes::new(&mut history, &mut backend).update(copy).unwrap();
    drop(held);
    assert!(report.sweep_failed.as_deref().is_some_and(|why| why.contains("sweep")), "{report:?}");
    assert_eq!(report.obstruction, None);
    let saved = history.repo().read_file(&Rev::Change(&letters), "a").unwrap();
    assert_eq!(saved.as_deref(), Some(b"edited\n".as_slice()));
}

/// On the real store, a save waits for the store lock at most its budget and defers. The journal keeps what
/// was written, so the next save carries it, and only that save's publish lets the journal drop it.
#[test]
fn a_save_that_cannot_take_the_store_lock_in_its_budget_defers_and_its_paths_are_saved_later() {
    let (dir, mut history) = history();
    let (change, letters) = new_change(history.repo(), &[("a", Some(b"base\n"))]);
    let mut backend = MemoryBackend::over(history.trees_mut()).unwrap();
    let copy = copy_writes(&mut history, &mut backend, "main", &change, "edited\n");
    let place = Lanes::new(&mut history, &mut backend).lane(copy).unwrap().place;
    let live = Lanes::new(&mut history, &mut backend).lane(copy).unwrap().live.unwrap().id;
    let written = Dirty::Paths([Touched { generation: live, path: "a".into() }].into());
    let saved_a = |history: &JjHistory| history.repo().read_file(&Rev::Change(&letters), "a").unwrap();

    let mut other = JjHistory::new(Repo::open(&dir.path().join("store"), &opts()).unwrap(), Default::default());
    let held = other.lock_publisher().unwrap();
    let started = std::time::Instant::now();
    let saved = Lanes::new(&mut history, &mut backend).save(copy, &written, Duration::from_millis(200)).unwrap();
    assert!(matches!(&saved, Saved::Deferred { why, .. } if why.contains("store lock")), "{saved:?}");
    assert!(started.elapsed() < Duration::from_secs(2), "the wait ends at the budget: {:?}", started.elapsed());
    assert_eq!(saved_a(&history).as_deref(), Some(b"base\n".as_slice()));
    assert_eq!(backend.journal(&place, None).unwrap().open().unwrap().dirty, written, "the journal keeps the paths");
    drop(held);

    let saved = Lanes::new(&mut history, &mut backend).save(copy, &Dirty::nothing(), Duration::from_secs(2)).unwrap();
    assert!(matches!(&saved, Saved::Done(report) if report.in_history), "{saved:?}");
    assert_eq!(saved_a(&history).as_deref(), Some(b"edited\n".as_slice()));
    assert!(backend.journal(&place, None).unwrap().open().unwrap().dirty.is_nothing());
}
