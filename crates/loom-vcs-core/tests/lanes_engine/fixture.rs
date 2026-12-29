//! A store with one change, its generations kept by one backend, and the reads the tests make of it.

use loom_vcs_core::lanes::backend::CopyBackend;
use loom_vcs_core::lanes::decide::Found;
use loom_vcs_core::lanes::decide::area::AreaEntry;
use loom_vcs_core::lanes::decide::prune::Location;
use loom_vcs_core::lanes::engine::{Lanes, Run, Step};
use loom_vcs_core::lanes::history::{ChangeTree, File, History};
use loom_vcs_core::lanes::ids::{ChangeId, CopyId, TreeId};
use loom_vcs_core::lanes::lane::{Binding, Lane, Retired};
use loom_vcs_core::lanes::memory::{MemoryHistory, Outside};

use super::disk::Disk;

pub struct Store<D: Disk = Outside> {
    pub history: MemoryHistory,
    pub backend: D::Backend,
    pub outside: D,
    pub change: ChangeId,
}

impl<D: Disk> Store<D> {
    /// A store whose change holds `files`.
    pub fn with(files: &[(&str, &str)]) -> Self {
        let (backend, outside) = D::make();
        let mut store = Self { history: MemoryHistory::new(), backend, outside, change: ChangeId::new(b"c1").unwrap() };
        store.move_change(files);
        store
    }

    /// Paths under `prefix` are ignored from now on.
    pub fn ignore(&mut self, prefix: &str) {
        self.outside.ignore(&mut self.backend, prefix);
    }

    /// Paths under `prefix` are a declared cache from now on.
    pub fn cache(&mut self, prefix: &str) {
        self.outside.cache(&mut self.backend, prefix);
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
            let found = self.backend.locate(&place, r).unwrap().location;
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
