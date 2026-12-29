//! A store with one change, over either history, and the reads the tests make of it.
//!
//! Every engine test runs twice (`on_both_histories!`): on the memory history, the reference, and on a real store,
//! which must behave the same.

use std::cell::Cell;
use std::rc::Rc;

use loom_vcs_core::engine::{BackendKind, Identity, JjHistory, Repo, Rev, StoreOptions};
use loom_vcs_core::lanes::backend::CopyBackend;
use loom_vcs_core::lanes::decide::Found;
use loom_vcs_core::lanes::decide::area::AreaEntry;
use loom_vcs_core::lanes::decide::prune::Location;
use loom_vcs_core::lanes::engine::{Lanes, Run, Step};
use loom_vcs_core::lanes::history::{Carry, ChangeTree, Edit, File, Head, History, Published, PublisherLock, Trees};
use loom_vcs_core::lanes::ids::{ChangeId, CopyId, TreeId};
use loom_vcs_core::lanes::lane::{Binding, Lane, Retired};
use loom_vcs_core::lanes::memory::{MemoryBackend, MemoryHistory, Outside};
use loom_vcs_core::lanes::trie::NodeStore;
use loom_vcs_core::network::Network;
use loom_vcs_fixtures::git;

/// What the tests do to a history besides running the engine on it: other writers moving changes and winning
/// compares, and reading the backups kept.
pub trait TestHistory: History + Sized {
    fn open() -> Self;
    /// A change of its own, holding the empty tree.
    fn new_change(&mut self) -> ChangeId;
    /// Another writer's operation that sets a change's tree.
    fn set_change(&mut self, change: &ChangeId, state: ChangeTree);
    /// Makes the next `publishes` publishes lose their compare, unless the publisher lock is held.
    fn interfere(&mut self, publishes: u32);
    /// Another writer sets `change` to `state` just before the next publish that does not hold the publisher lock;
    /// each call queues one more.
    fn race(&mut self, change: &ChangeId, state: ChangeTree);
    /// The most publishes that lost their compare in a row before one won.
    fn longest_losing(&self) -> u32;
    /// Trees kept whole because no single commit could take them.
    fn backups(&self) -> Vec<TreeId>;
}

impl TestHistory for MemoryHistory {
    fn open() -> Self {
        MemoryHistory::new()
    }

    fn new_change(&mut self) -> ChangeId {
        ChangeId::new(&[1; 16]).unwrap()
    }

    fn set_change(&mut self, change: &ChangeId, state: ChangeTree) {
        MemoryHistory::set_change(self, change, state)
    }

    fn interfere(&mut self, publishes: u32) {
        MemoryHistory::interfere(self, publishes)
    }

    fn race(&mut self, change: &ChangeId, state: ChangeTree) {
        MemoryHistory::race(self, change, state)
    }

    fn longest_losing(&self) -> u32 {
        MemoryHistory::longest_losing(self)
    }

    fn backups(&self) -> Vec<TreeId> {
        MemoryHistory::backups(self).to_vec()
    }
}

/// A store in a scratch directory, with a second handle on it for the other writers the tests stage, as another
/// process would be.
pub struct JjTestHistory {
    history: JjHistory,
    other: JjHistory,
    interference: u32,
    races: Vec<(ChangeId, ChangeTree)>,
    losing: u32,
    longest_losing: u32,
    publisher_locked: Rc<Cell<bool>>,
    dir: tempfile::TempDir,
}

fn options(seed: Option<u64>) -> StoreOptions {
    StoreOptions {
        identity: Identity { name: "Test Person".into(), email: "person@example.com".into() },
        fixed_time: Some("2026-01-02T03:04:05Z".into()),
        id_seed: seed,
        keep: Default::default(),
        signer: None,
        network: Network::isolated(),
    }
}

/// jj's letter form of a change id, back to its bytes.
fn change_id(letters: &str) -> ChangeId {
    let digit = |c: u8| b'z' - c;
    let bytes: Vec<u8> = letters.as_bytes().chunks(2).map(|pair| (digit(pair[0]) << 4) | digit(pair[1])).collect();
    ChangeId::new(&bytes).unwrap()
}

/// A change id in jj's letter form.
fn letters(change: &ChangeId) -> String {
    let letter = |nibble: u8| char::from(b'z' - nibble);
    change.as_bytes().iter().flat_map(|byte| [letter(byte >> 4), letter(byte & 0xf)]).collect()
}

impl JjTestHistory {
    /// Another writer moves `change` to `state`, through the other handle.
    fn other_sets(&mut self, change: &ChangeId, state: ChangeTree) {
        match state {
            ChangeTree::One(tree) => self.other_carries(change, tree),
            ChangeTree::Immutable(tree) => {
                self.other_carries(change, tree);
                self.land(change);
            }
            ChangeTree::Gone => self.other.repo().abandon(&Rev::Change(&letters(change)), &Default::default()).unwrap(),
            ChangeTree::Divergent => panic!("a store never lets a change of ours have two visible commits"),
        }
    }

    fn other_carries(&mut self, change: &ChangeId, tree: TreeId) {
        loop {
            let head = self.other.head().unwrap();
            let ChangeTree::One(base) = self.other.change_tree(&head, change).unwrap() else { panic!("no tree") };
            let carry = Carry { change: change.clone(), base, captured: tree.clone() };
            let edit = Edit { lanes: head.lanes, carries: vec![carry], backups: vec![] };
            if let Published::Done(_) = self.other.publish(&head, edit).unwrap() {
                return;
            }
        }
    }

    /// Someone else puts the change's commit on trunk, and a fetch shows it there: no save may rewrite it now.
    fn land(&mut self, change: &ChangeId) {
        let repo = self.other.repo();
        let commit = repo.show(&Rev::Change(&letters(change))).unwrap().commit_id;
        let trunk = self.dir.path().join("trunk.git");
        let host = git::Repo::init_bare(&trunk);
        repo.authorize_local_remote(&trunk).unwrap();
        let bridge = git::Repo::open(&repo.git_dir(), &host);
        bridge.git(&["push", "--quiet", "--force", trunk.to_str().unwrap(), &format!("{commit}:refs/heads/main")]);
        repo.fetch("origin", trunk.to_str().unwrap(), &Default::default()).unwrap();
    }

    fn lose(&mut self) -> Published {
        self.losing += 1;
        self.longest_losing = self.longest_losing.max(self.losing);
        Published::Moved
    }
}

impl TestHistory for JjTestHistory {
    fn open() -> Self {
        let dir = loom_vcs_fixtures::scratch();
        let root = dir.path().join("store");
        let repo = Repo::init(&root, BackendKind::Git, &options(Some(7))).unwrap();
        let other = Repo::open(&root, &options(None)).unwrap();
        Self {
            history: JjHistory::new(repo, Default::default()),
            other: JjHistory::new(other, Default::default()),
            interference: 0,
            races: vec![],
            losing: 0,
            longest_losing: 0,
            publisher_locked: Rc::default(),
            dir,
        }
    }

    fn new_change(&mut self) -> ChangeId {
        let repo = self.history.repo();
        let root = repo.root_commit_id();
        let written = repo.write_change(&Rev::Commit(&root), &[], "change", &Default::default()).unwrap();
        change_id(&written.change_id)
    }

    fn set_change(&mut self, change: &ChangeId, state: ChangeTree) {
        self.other_sets(change, state)
    }

    fn interfere(&mut self, publishes: u32) {
        self.interference = publishes;
    }

    fn race(&mut self, change: &ChangeId, state: ChangeTree) {
        self.races.push((change.clone(), state));
    }

    fn longest_losing(&self) -> u32 {
        self.longest_losing
    }

    fn backups(&self) -> Vec<TreeId> {
        self.history.backups().unwrap()
    }
}

impl History for JjTestHistory {
    fn head(&self) -> loom_vcs_core::Result<Head> {
        self.history.head()
    }

    fn change_tree(&self, at: &Head, change: &ChangeId) -> loom_vcs_core::Result<ChangeTree> {
        self.history.change_tree(at, change)
    }

    fn publish(&mut self, base: &Head, edit: Edit) -> loom_vcs_core::Result<Published> {
        if !self.publisher_locked.get() {
            if self.interference > 0 {
                self.interference -= 1;
                let head = self.other.head()?;
                let unchanged = Edit { lanes: head.lanes, carries: vec![], backups: vec![] };
                self.other.publish(&head, unchanged)?;
                return Ok(self.lose());
            }
            if !self.races.is_empty() {
                let (change, state) = self.races.remove(0);
                self.other_sets(&change, state);
            }
        }
        match self.history.publish(base, edit)? {
            Published::Moved => Ok(self.lose()),
            done => {
                self.losing = 0;
                Ok(done)
            }
        }
    }

    fn holds_backup(&self, tree: &TreeId) -> loom_vcs_core::Result<bool> {
        self.history.holds_backup(tree)
    }

    fn sweep_if_due(&mut self) -> loom_vcs_core::Result<()> {
        self.history.sweep_if_due()
    }

    fn bound_waits(&mut self, until: Option<std::time::Instant>) {
        self.history.bound_waits(until);
    }

    fn lock_publisher(&mut self) -> loom_vcs_core::Result<Box<dyn PublisherLock>> {
        let lock = self.history.lock_publisher()?;
        self.publisher_locked.set(true);
        Ok(Box::new(TestPublisherLock { _lock: lock, locked: self.publisher_locked.clone() }))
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

struct TestPublisherLock {
    _lock: Box<dyn PublisherLock>,
    locked: Rc<Cell<bool>>,
}

impl PublisherLock for TestPublisherLock {}

impl Drop for TestPublisherLock {
    fn drop(&mut self) {
        self.locked.set(false);
    }
}

/// Runs each named generic test on the memory history and on a real store.
#[macro_export]
macro_rules! on_both_histories {
    ($($name:ident),* $(,)?) => {
        mod memory {
            $(
                #[test]
                fn $name() {
                    super::$name::<loom_vcs_core::lanes::memory::MemoryHistory>()
                }
            )*
        }
        mod jj {
            $(
                #[test]
                fn $name() {
                    super::$name::<$crate::fixture::JjTestHistory>()
                }
            )*
        }
    };
}

/// Runs each named generic test on the memory history alone: what it tests, a change with several visible commits,
/// a store never lets happen to a change of ours.
#[macro_export]
macro_rules! on_memory_history {
    ($($name:ident),* $(,)?) => {
        mod memory_only {
            $(
                #[test]
                fn $name() {
                    super::$name::<loom_vcs_core::lanes::memory::MemoryHistory>()
                }
            )*
        }
    };
}

pub struct Store<H: TestHistory> {
    pub history: H,
    pub backend: MemoryBackend,
    pub outside: Outside,
    pub change: ChangeId,
}

/// A store on the memory history, for what only the reference history measures.
pub type MemoryStore = Store<MemoryHistory>;

impl<H: TestHistory> Store<H> {
    /// A store whose change holds `files`.
    pub fn with(files: &[(&str, &str)]) -> Self {
        let mut history = H::open();
        let backend = MemoryBackend::over(history.trees_mut()).unwrap();
        let outside = backend.outside();
        let change = history.new_change();
        let mut store = Self { history, backend, outside, change };
        store.move_change(files);
        store
    }

    pub fn lanes(&mut self) -> Lanes<'_> {
        Lanes::new(&mut self.history, &mut self.backend)
    }

    /// Another writer moves the change to a tree holding `files`.
    pub fn move_change(&mut self, files: &[(&str, &str)]) {
        let tree = self.tree(files);
        let change = self.change.clone();
        self.history.set_change(&change, ChangeTree::One(tree));
    }

    /// Another writer edits one file of the change.
    pub fn edit_change(&mut self, path: &str, bytes: &str) {
        let head = self.history.head().unwrap();
        let ChangeTree::One(tree) = self.history.change_tree(&head, &self.change).unwrap() else { panic!("no tree") };
        let edit = [(path.to_string(), Some(File::normal(bytes.as_bytes())))];
        let next = self.history.trees_mut().edit(&tree, &edit).unwrap();
        let change = self.change.clone();
        self.history.set_change(&change, ChangeTree::One(next));
    }

    pub fn tree(&mut self, files: &[(&str, &str)]) -> TreeId {
        let trees = self.history.trees_mut();
        let empty = trees.empty_tree().unwrap();
        let edits: Vec<_> = files.iter().map(|(p, b)| (p.to_string(), Some(File::normal(b.as_bytes())))).collect();
        trees.edit(&empty, &edits).unwrap()
    }

    pub fn create(&mut self, name: &str) -> CopyId {
        let change = self.change.clone();
        let (copy, report) = self.lanes().create(name, &change).unwrap();
        assert!(report.published && report.obstruction.is_none(), "{report:?}");
        copy
    }

    pub fn lane(&mut self, copy: CopyId) -> Lane {
        self.lanes().lane(copy).unwrap()
    }

    pub fn retired(&self, copy: CopyId) -> Vec<Retired> {
        self.history.head().unwrap().lanes.retired(self.history.nodes(), copy).unwrap()
    }

    pub fn change_file(&self, path: &str) -> Option<String> {
        let head = self.history.head().unwrap();
        let ChangeTree::One(tree) = self.history.change_tree(&head, &self.change).unwrap() else { panic!("no tree") };
        self.history.trees().file(&tree, path).unwrap().map(|f| text(f.bytes))
    }

    /// What a reader of the copy's name sees.
    pub fn read(&mut self, copy: CopyId, path: &str) -> Option<String> {
        let place = self.lane(copy).place;
        self.outside.read_at_name(self.history.trees(), &place, path).unwrap().map(text)
    }

    pub fn read_generation(&self, generation: &Binding, path: &str) -> Option<String> {
        self.outside.read(self.history.trees(), generation, path).unwrap().map(text)
    }

    pub fn write(&mut self, copy: CopyId, path: &str, bytes: &str) {
        let place = self.lane(copy).place;
        self.outside.write_at_name(&place, path, Some(bytes.as_bytes())).unwrap();
    }

    pub fn at_name(&mut self, copy: CopyId) -> Found {
        let lane = self.lane(copy);
        self.backend.observe_name(&lane.place, lane.live.as_ref()).unwrap()
    }

    /// Every slot in the copy's area holds a retired generation or an entry recorded as another process's, and each
    /// retired generation is in its slot: nothing leaked, and a prune will find each one.
    pub fn assert_no_leak(&mut self, copy: CopyId) {
        let place = self.lane(copy).place;
        let retired = self.retired(copy);
        let lanes = self.history.head().unwrap().lanes;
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
            let (found, _) = self.backend.locate(&place, r).unwrap();
            assert_eq!(found, Location::Slot, "retired generation {} is not in slot {}", r.generation.id, r.slot);
        }
    }
}

pub fn text(bytes: Box<[u8]>) -> String {
    String::from_utf8(bytes.into_vec()).unwrap()
}

/// Runs steps until the run is at `step`.
pub fn run_to(run: &mut Run, step: Step) {
    while run.at() != step {
        assert!(run.step().unwrap().is_none(), "the run ended before {step:?}");
    }
}
