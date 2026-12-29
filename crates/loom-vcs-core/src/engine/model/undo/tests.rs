//! The change model on a real store. Trunk is a local tag, so what it holds is immutable; every operation is written
//! through the publisher with the attributes its command records. Each change of ours writes files of its own and
//! trunk writes others, so a change's own diff that touches a file it does not own is content that leaked in.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use futures::StreamExt as _;
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{MutableRepo, Repo as _};
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset::RevsetExpression;
use jj_lib::rewrite::CommitRewriter;

use super::*;
use crate::engine::history::JjHistory;
use crate::engine::model::carry::{save_tree, write_unique};
use crate::engine::model::versions::{Landing, Note};
use crate::engine::model::{Identity, Rev, StoreOptions};
use crate::engine::store::BackendKind;
use crate::lanes::engine::Lanes;
use crate::lanes::history::History as _;
use crate::lanes::lane::Lane;
use crate::lanes::memory::MemoryBackend;
use crate::network::Network;

const TRUNK: &str = "trunk";

/// A store whose trunk is a local tag on a first commit that holds `t0.txt`.
struct Fixture {
    _dir: tempfile::TempDir,
    history: JjHistory,
    /// Who the next operation is by.
    prov: Provenance,
    trunk_files: usize,
}

/// Landings kept in memory, in place of the record store.
#[derive(Default)]
struct Landings(HashMap<ids::ChangeId, Landing>);

impl Landed for Landings {
    fn landed(&self, change: &ids::ChangeId) -> Result<Option<Landing>> {
        Ok(self.0.get(change).cloned())
    }
}

fn actor(name: &str) -> Provenance {
    [("loom-vcs.agent".to_string(), name.to_string())].into()
}

fn options() -> StoreOptions {
    StoreOptions {
        identity: Identity { name: "T".into(), email: "t@example.com".into() },
        fixed_time: Some("2026-01-02T03:04:05Z".into()),
        id_seed: None,
        keep: Default::default(),
        signer: None,
        network: Network::isolated(),
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = Repo::init(&dir.path().join("store"), BackendKind::Git, &options()).unwrap();
        let prov = actor("a");
        let fixture = Self { _dir: dir, history: JjHistory::new(repo, prov.clone()), prov, trunk_files: 0 };
        let root = fixture.repo().jj_store().root_commit_id().clone();
        fixture.op(|tx, f| {
            let first = f.write(tx, &[root], &[("t0.txt", Some("trunk 0\n"))], "trunk 0");
            tx.set_local_tag_target(RefName::new(TRUNK), RefTarget::normal(first.id().clone()));
        });
        fixture
    }

    fn repo(&self) -> &Repo {
        self.history.repo()
    }

    /// Writes one operation and returns its id.
    fn op(&self, edit: impl FnOnce(&mut MutableRepo, &Self)) -> String {
        let writer = self.repo().write(&self.prov).unwrap();
        let mut tx = writer.head.start_transaction();
        edit(tx.repo_mut(), self);
        writer.commit(tx, "test").unwrap().op_id().hex()
    }

    /// Writes one operation with an attribute its command records, like `loom-vcs.split`.
    fn op_with(&self, key: &str, edit: impl FnOnce(&mut MutableRepo, &Self) -> String) -> String {
        let writer = self.repo().write(&self.prov).unwrap();
        let mut tx = writer.head.start_transaction();
        let value = edit(tx.repo_mut(), self);
        tx.set_attribute(key.into(), value);
        writer.commit(tx, "test").unwrap().op_id().hex()
    }

    /// Writes an operation on the head without publishing it: the other side of a two-version merge, as another
    /// device or a concurrent writer made it.
    fn side(&self, edit: impl FnOnce(&mut MutableRepo, &Self)) -> String {
        let writer = self.repo().write(&self.prov).unwrap();
        let mut tx = writer.head.start_transaction();
        edit(tx.repo_mut(), self);
        writer.write_operation(tx, "side").unwrap().operation().id().hex()
    }

    fn head_op(&self) -> String {
        self.repo().head().unwrap().op_id().hex()
    }

    fn tree(&self, base: &MergedTree, files: &[(&str, Option<&str>)]) -> MergedTree {
        let mut builder = MergedTreeBuilder::new(base.clone());
        for (path, text) in files {
            let path = RepoPathBuf::from_internal_string(*path).unwrap();
            let value = text.map(|text| {
                let mut bytes = futures::io::Cursor::new(text.as_bytes().to_vec());
                let id = block_on(self.repo().jj_store().write_file(&path, &mut bytes)).unwrap();
                TreeValue::File { id, executable: false, copy_id: jj_lib::backend::CopyId::placeholder() }
            });
            builder.set_or_remove(path, value);
        }
        block_on(builder.write_tree()).unwrap()
    }

    /// A new commit on `parents` with `files` changed from their merged tree.
    fn write(&self, tx: &mut MutableRepo, parents: &[CommitId], files: &[(&str, Option<&str>)], text: &str) -> Commit {
        let parent_commits: Vec<Commit> = parents.iter().map(|id| tx.store().get_commit(id).unwrap()).collect();
        let onto = block_on(jj_lib::rewrite::merge_commit_trees(tx, &parent_commits)).unwrap();
        let tree = self.tree(&onto, files);
        let builder = tx.new_commit(parents.to_vec(), tree).set_description(text).detach();
        block_on(write_unique(tx, builder)).unwrap()
    }

    fn trunk(&self) -> CommitId {
        let head = self.repo().head().unwrap();
        head.view().get_local_tag(RefName::new(TRUNK)).as_normal().unwrap().clone()
    }

    /// Moves trunk on by a commit that writes `files`, a file of trunk's own when none are given.
    fn advance_trunk_with(&mut self, files: &[(&str, Option<&str>)]) -> CommitId {
        self.trunk_files += 1;
        let (trunk, own) = (self.trunk(), format!("t{}.txt", self.trunk_files));
        let files = if files.is_empty() { vec![(own.as_str(), Some("trunk\n"))] } else { files.to_vec() };
        let mut moved = None;
        self.op(|tx, f| {
            let next = f.write(tx, &[trunk], &files, "trunk");
            tx.set_local_tag_target(RefName::new(TRUNK), RefTarget::normal(next.id().clone()));
            moved = Some(next.id().clone());
        });
        moved.unwrap()
    }

    fn advance_trunk(&mut self) -> CommitId {
        self.advance_trunk_with(&[])
    }

    /// A new change of ours on `parent` that writes `file`, described by the file's name.
    fn change_on(&self, parent: &CommitId, file: &str) -> ChangeId {
        let mut made = None;
        self.op(|tx, f| {
            made = Some(f.write(tx, std::slice::from_ref(parent), &[(file, Some("1\n"))], file).change_id().clone())
        });
        made.unwrap()
    }

    fn commit(&self, change: &ChangeId) -> Commit {
        let head = self.repo().head().unwrap();
        let id = only_commit(head.as_ref(), change).unwrap().unwrap_or_else(|| panic!("{change:?} is gone"));
        head.store().get_commit(&id).unwrap()
    }

    fn id(&self, change: &ChangeId) -> CommitId {
        self.commit(change).id().clone()
    }

    fn gone(&self, change: &ChangeId) -> bool {
        only_commit(self.repo().head().unwrap().as_ref(), change).unwrap().is_none()
    }

    /// Sets `files` in a change as a save does: its commit is rewritten and what is above it restacks.
    fn edit(&self, change: &ChangeId, files: &[(&str, Option<&str>)]) -> String {
        self.op(|tx, f| {
            let commit = f.commit(change);
            let tree = f.tree(&commit.tree(), files);
            save_tree(tx, &commit, tree).unwrap();
        })
    }

    fn describe(&self, change: &ChangeId, text: &str) -> String {
        self.op(|tx, f| {
            let builder = block_on(tx.rewrite_commit(&f.commit(change))).set_description(text).detach();
            block_on(write_unique(tx, builder)).unwrap();
        })
    }

    /// Moves a change onto `onto` with what is above it, as `rebase` and `move` do.
    fn move_onto(&self, change: &ChangeId, onto: &CommitId) -> String {
        self.op(|tx, f| move_in(tx, &f.commit(change), onto))
    }

    /// Squashes a change into its one parent, as `squash` does: the parent takes its own patch and what was above it.
    fn squash(&self, change: &ChangeId) -> String {
        self.op(|tx, f| {
            let child = f.commit(change);
            let [parent] = child.parent_ids() else { panic!("squash takes a change with one parent") };
            let parent = tx.store().get_commit(parent).unwrap();
            tx.record_abandoned_commit(&child);
            save_tree(tx, &parent, child.tree()).unwrap();
        })
    }

    /// Splits `files` of a change off into a new change on top of it, recorded as `split` records it.
    fn split(&self, change: &ChangeId, files: &[&str]) -> (ChangeId, String) {
        let mut top = None;
        let op = self.op_with(SPLIT, |tx, f| {
            let whole = f.commit(change);
            let removed: Vec<(&str, Option<&str>)> = files.iter().map(|file| (*file, None)).collect();
            let bottom = save_tree(tx, &whole, f.tree(&whole.tree(), &removed)).unwrap();
            let builder = tx.new_commit(vec![bottom.id().clone()], whole.tree()).set_description("top").detach();
            let half = block_on(write_unique(tx, builder)).unwrap();
            top = Some(half.change_id().clone());
            format!("{} {}", change.reverse_hex(), half.change_id().reverse_hex())
        });
        (top.unwrap(), op)
    }

    fn abandon(&self, change: &ChangeId) -> String {
        self.op(|tx, f| tx.record_abandoned_commit(&f.commit(change)))
    }

    /// The paths a commit's own patch touches.
    fn own_diff(&self, commit: &Commit) -> BTreeSet<String> {
        let head = self.repo().head().unwrap();
        let parents = block_on(commit.parent_tree(head.index())).unwrap();
        let (before, after) = (entries(&parents), entries(&commit.tree()));
        let paths: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
        paths.into_iter().filter(|path| before.get(*path) != after.get(*path)).cloned().collect()
    }

    fn own(&self, change: &ChangeId) -> BTreeSet<String> {
        self.own_diff(&self.commit(change))
    }

    fn read(&self, change: &ChangeId, path: &str) -> Option<String> {
        let id = self.id(change).hex();
        let bytes = self.repo().read_file(&Rev::Commit(&id), path).unwrap();
        bytes.map(|bytes| String::from_utf8(bytes).unwrap())
    }

    /// Every visible commit of ours: not trunk, not a tag, not the root.
    fn ours(&self) -> Vec<Commit> {
        let head = self.repo().head().unwrap();
        let immutable = Immutable::of(head.as_ref(), self.repo().git_store()).unwrap();
        let all = RevsetExpression::visible_heads().ancestors().evaluate(head.as_ref()).unwrap();
        let mut stream = all.stream();
        let mut out = vec![];
        while let Some(id) = block_on(stream.next()) {
            let id = id.unwrap();
            if id != *head.store().root_commit_id() && !immutable.contains(&id).unwrap() {
                out.push(head.store().get_commit(&id).unwrap());
            }
        }
        out
    }

    fn undo(&self, op: &str) -> ModelReport {
        self.undo_landed(op, &Landings::default())
    }

    fn undo_landed(&self, op: &str, landed: &dyn Landed) -> ModelReport {
        self.repo().undo(UndoTarget::Op(op), landed, &self.prov).unwrap()
    }

    fn undo_last(&self) -> ModelReport {
        self.repo().undo(UndoTarget::Last, &Landings::default(), &self.prov).unwrap()
    }

    fn undo_to(&self, op: &str, any_actor: bool) -> ModelReport {
        self.repo().undo_to(op, any_actor, &Landings::default(), &self.prov).unwrap()
    }

    fn merge(&self, base: &str, theirs: &str, landed: &dyn Landed) -> ModelReport {
        self.repo().merge_states(base, theirs, landed, &self.prov).unwrap()
    }

    /// Lands `change` as it is now, the way a host that squashes does: trunk moves on by a commit of its own that
    /// holds the change's files. No carry yet.
    fn land(&mut self, change: &ChangeId) -> Landing {
        let sent = self.commit(change);
        let contents: Vec<(String, Option<String>)> =
            self.own_diff(&sent).into_iter().map(|file| (file.clone(), self.read(change, &file))).collect();
        let files: Vec<(&str, Option<&str>)> = contents.iter().map(|(f, c)| (f.as_str(), c.as_deref())).collect();
        let landed = self.advance_trunk_with(&files);
        Landing {
            change: key(change),
            sent: ids::CommitId::new(sent.id().as_bytes()).unwrap(),
            landed: ids::CommitId::new(landed.as_bytes()).unwrap(),
            carry: None,
        }
    }

    fn lanes(&self) -> Vec<Lane> {
        let nodes = DiskNodes::new(self.repo().root());
        let records = Records::read(&nodes, self.repo().git_store().head().unwrap().records).unwrap();
        records.lanes.lanes(&nodes).unwrap()
    }

    fn lane(&self, copy: CopyId) -> Lane {
        self.lanes().into_iter().find(|lane| lane.id == copy).unwrap()
    }
}

fn move_in(tx: &mut MutableRepo, commit: &Commit, onto: &CommitId) {
    let builder = block_on(CommitRewriter::new(tx, commit.clone(), vec![onto.clone()]).rebase()).unwrap().detach();
    block_on(write_unique(tx, builder)).unwrap();
}

fn entries(tree: &MergedTree) -> BTreeMap<String, jj_lib::backend::MergedTreeValue> {
    let listed: Vec<_> = block_on(tree.entries().collect());
    listed.into_iter().map(|(path, value)| (path.as_internal_file_string().to_string(), value.unwrap())).collect()
}

fn notes(report: &ModelReport) -> Vec<&Note> {
    report.notes.iter().map(|note| &note.note).collect()
}

fn key(change: &ChangeId) -> ids::ChangeId {
    ids::ChangeId::new(change.as_bytes()).unwrap()
}

fn paths(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn landings(landing: Landing) -> Landings {
    Landings([(landing.change.clone(), landing)].into())
}

fn landed_commit(landing: &Landing) -> CommitId {
    CommitId::new(landing.landed.as_bytes().to_vec())
}

fn predecessors(f: &Fixture, commit: &CommitId) -> Vec<CommitId> {
    let head = f.repo().head().unwrap();
    head.operation().predecessors_for_commit(commit).unwrap().to_vec()
}

// No change's own diff holds trunk or parent content, and a merged commit keeps both versions.

/// Undoing a sync after trunk moved returns the change to the trunk commit it was on, and a save made since stays.
#[test]
fn undoing_a_sync_after_trunk_moved_returns_to_the_old_trunk_and_keeps_later_saves() {
    let mut f = Fixture::new();
    let t0 = f.trunk();
    let a = f.change_on(&t0, "a.txt");
    let b = f.change_on(&f.id(&a), "b.txt");
    let t1 = f.advance_trunk();
    let sync = f.move_onto(&a, &t1);
    f.advance_trunk();
    f.edit(&a, &[("a.txt", Some("2\n"))]);
    let synced = f.commit(&a);

    f.undo(&sync);
    let back = f.commit(&a);
    assert_eq!(back.parent_ids(), [t0]);
    assert_eq!(f.own(&a), paths(&["a.txt"]));
    assert_eq!(f.read(&a, "a.txt").as_deref(), Some("2\n"), "the save after the sync stays");
    assert_eq!(f.commit(&b).parent_ids(), [back.id().clone()]);
    assert_eq!(f.own(&b), paths(&["b.txt"]));
    let both = predecessors(&f, back.id());
    assert_eq!(both.len(), 2, "both versions: {both:?}");
    assert!(both.contains(synced.id()));
}

/// Undoing a move puts the change back on the change it left, as that change is now, with its own patch alone.
#[test]
fn undoing_a_move_puts_the_change_back_without_trunk_or_parent_content() {
    let mut f = Fixture::new();
    let t0 = f.trunk();
    let a = f.change_on(&t0, "a.txt");
    let b = f.change_on(&t0, "b.txt");
    let c = f.change_on(&f.id(&a), "c.txt");
    let moved = f.move_onto(&c, &f.id(&b));
    let t1 = f.advance_trunk();
    f.move_onto(&a, &t1);
    f.edit(&c, &[("c.txt", Some("2\n"))]);

    f.undo(&moved);
    assert_eq!(f.commit(&c).parent_ids(), [f.id(&a)]);
    assert_eq!(f.own(&c), paths(&["c.txt"]));
    assert_eq!(f.read(&c, "c.txt").as_deref(), Some("2\n"));
    assert_eq!(f.read(&c, "t1.txt").as_deref(), Some("trunk\n"), "it sits on a, which moved onto trunk since");
}

/// Undoing a squash with changes above it gives the squashed change back its own patch and its place.
#[test]
fn undoing_a_squash_with_changes_above_gives_each_change_its_own_patch_back() {
    let f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a.txt");
    let b = f.change_on(&f.id(&a), "b.txt");
    let c = f.change_on(&f.id(&b), "c.txt");
    let squashed = f.squash(&b);
    assert!(f.gone(&b));
    f.edit(&c, &[("c.txt", Some("2\n"))]);
    f.edit(&a, &[("a.txt", Some("2\n"))]);

    f.undo(&squashed);
    assert_eq!(f.own(&a), paths(&["a.txt"]));
    assert_eq!(f.read(&a, "a.txt").as_deref(), Some("2\n"));
    assert_eq!(f.commit(&b).parent_ids(), [f.id(&a)]);
    assert_eq!(f.own(&b), paths(&["b.txt"]));
    assert_eq!(f.commit(&c).parent_ids(), [f.id(&b)]);
    assert_eq!(f.own(&c), paths(&["c.txt"]));
    assert_eq!(f.read(&c, "c.txt").as_deref(), Some("2\n"));
}

/// Two versions of a change, one only restacked onto a newer trunk and one edited, merge into the edit on the newer
/// trunk, with both versions as predecessors.
#[test]
fn a_two_version_merge_with_one_side_restacked_keeps_the_edit_on_the_new_parent() {
    let mut f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a.txt");
    let t1 = f.advance_trunk();
    let base = f.head_op();
    let theirs = f.side(|tx, f| move_in(tx, &f.commit(&a), &t1));
    f.edit(&a, &[("a.txt", Some("2\n"))]);
    let ours = f.commit(&a);

    f.merge(&base, &theirs, &Landings::default());
    let merged = f.commit(&a);
    assert_eq!(merged.parent_ids(), [t1]);
    assert_eq!(f.own(&a), paths(&["a.txt"]));
    assert_eq!(f.read(&a, "a.txt").as_deref(), Some("2\n"));
    let both = predecessors(&f, merged.id());
    assert_eq!(both.len(), 2, "both versions: {both:?}");
    assert!(both.contains(ours.id()));
}

/// A small deterministic generator, so a failing sequence replays from its seed.
struct Steps(u64);

impl Steps {
    fn next(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % below as u64) as usize
    }
}

/// Random sequences of syncs, moves, squashes, saves, new changes, undos of any earlier operation (undos among them)
/// and two-version merges, with trunk moving in between. Every save writes a file of its own, named for its change,
/// so no two writes touch one file: after every step no change's own diff touches a trunk file or a file another
/// change's own diff touches, and nothing is conflicted. Sequences are 40 steps long: an undo that puts a version's
/// whole tree on parents that moved since needs a move, a trunk move and the undo in that order, which 14 steps
/// rarely make; the test fails if no sequence made it.
#[test]
fn no_own_diff_holds_trunk_or_parent_content_over_random_sequences() {
    let mut undone_after_trunk = 0;
    for seed in 1..=24u64 {
        let mut f = Fixture::new();
        let mut steps = Steps(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut owned: Vec<(ChangeId, String)> = vec![];
        let mut ops: Vec<String> = vec![];
        let mut done = vec![];
        // Moves since trunk last moved, and moves trunk moved after.
        let (mut moved, mut moved_before_trunk): (Vec<String>, Vec<String>) = (vec![], vec![]);
        for step in 0..40 {
            let live: Vec<(ChangeId, String)> = owned.iter().filter(|(c, _)| !f.gone(c)).cloned().collect();
            let pick = |steps: &mut Steps| live[steps.next(live.len())].clone();
            match if live.is_empty() { 5 } else { steps.next(8) } {
                0 => {
                    f.advance_trunk();
                    moved_before_trunk.append(&mut moved);
                    done.push("trunk");
                }
                1 => {
                    let root = root_of(&f, &pick(&mut steps).0);
                    ops.push(f.move_onto(&root, &f.trunk()));
                    done.push("sync");
                }
                2 => {
                    let (change, _) = pick(&mut steps);
                    let at = f.id(&change);
                    let mut targets: Vec<CommitId> =
                        live.iter().map(|(c, _)| f.id(c)).filter(|id| !is_ancestor(&f, &at, id)).collect();
                    targets.push(f.trunk());
                    let onto = targets[steps.next(targets.len())].clone();
                    let op = f.move_onto(&change, &onto);
                    moved.push(op.clone());
                    ops.push(op);
                    done.push("move");
                }
                3 => {
                    let (change, _) = pick(&mut steps);
                    let parent = f.commit(&change).parent_ids()[0].clone();
                    if f.ours().iter().any(|c| *c.id() == parent) {
                        ops.push(f.squash(&change));
                        done.push("squash");
                    }
                }
                4 => {
                    let (change, name) = pick(&mut steps);
                    ops.push(f.edit(&change, &[(&format!("{name}.{step}.txt"), Some("saved\n"))]));
                    done.push("save");
                }
                5 => {
                    let mut targets: Vec<CommitId> = live.iter().map(|(c, _)| f.id(c)).collect();
                    targets.push(f.trunk());
                    let onto = targets[steps.next(targets.len())].clone();
                    let name = format!("c{}", owned.len());
                    owned.push((f.change_on(&onto, &format!("{name}.txt")), name));
                    ops.push(f.head_op());
                    done.push("new");
                }
                6 => {
                    let op = ops[steps.next(ops.len())].clone();
                    undone_after_trunk += usize::from(moved_before_trunk.contains(&op));
                    ops.push(f.undo(&op).op);
                    done.push("undo");
                }
                _ => {
                    let base = f.head_op();
                    let (root, trunk) = (root_of(&f, &pick(&mut steps).0), f.trunk());
                    let theirs = f.side(|tx, f| move_in(tx, &f.commit(&root), &trunk));
                    let (change, name) = pick(&mut steps);
                    f.edit(&change, &[(&format!("{name}.{step}.txt"), Some("ours\n"))]);
                    ops.push(f.merge(&base, &theirs, &Landings::default()).op);
                    done.push("merge");
                }
            }
            check_owned(&f, &owned, &format!("seed {seed}, after {done:?}"));
        }
    }
    assert!(undone_after_trunk > 0, "no sequence undid a move after trunk moved on since it");
}

/// The change at the bottom of `change`'s stack of ours.
fn root_of(f: &Fixture, change: &ChangeId) -> ChangeId {
    let ours: HashMap<CommitId, Commit> = f.ours().into_iter().map(|c| (c.id().clone(), c)).collect();
    let mut at = f.commit(change);
    while let Some(parent) = at.parent_ids().iter().find_map(|p| ours.get(p)) {
        at = parent.clone();
    }
    at.change_id().clone()
}

fn is_ancestor(f: &Fixture, ancestor: &CommitId, of: &CommitId) -> bool {
    block_on(f.repo().head().unwrap().index().is_ancestor(ancestor, of)).unwrap()
}

/// `owned` names each change of the run by the prefix of the files it writes.
fn check_owned(f: &Fixture, owned: &[(ChangeId, String)], context: &str) {
    let mut seen: HashMap<String, ChangeId> = HashMap::new();
    for commit in f.ours() {
        assert!(!commit.has_conflict(), "{context}: {:?} is conflicted", commit.change_id());
        for path in f.own_diff(&commit) {
            let name = path.split('.').next().unwrap_or_default();
            assert!(owned.iter().any(|(_, owner)| owner == name), "{context}: {:?} touches {path}", commit.change_id());
            if let Some(other) = seen.insert(path.clone(), commit.change_id().clone()) {
                panic!("{context}: {path} is in the own diffs of {other:?} and {:?}", commit.change_id());
            }
        }
    }
}

// Parent edges.

/// Both sides moved a change to different parents: it keeps the parents it has, and the note names both options.
#[test]
fn both_sides_moving_a_change_is_a_parent_conflict_never_a_pick() {
    let f = Fixture::new();
    let t0 = f.trunk();
    let (a, b) = (f.change_on(&t0, "a.txt"), f.change_on(&t0, "b.txt"));
    let c = f.change_on(&t0, "c.txt");
    let moved = f.move_onto(&c, &f.id(&a));
    f.move_onto(&c, &f.id(&b));

    let report = f.undo(&moved);
    assert!(matches!(notes(&report)[..], [Note::ParentConflict { .. }]), "{report:?}");
    assert_eq!(f.commit(&c).parent_ids(), [f.id(&b)]);
    assert_eq!(f.own(&c), paths(&["c.txt"]));
}

/// One side moved a onto b and the other b onto a: the merge would make a cycle, so one of them keeps its parents with
/// a parent conflict and the other takes its move.
#[test]
fn a_merge_that_would_make_a_cycle_is_a_parent_conflict() {
    let f = Fixture::new();
    let t0 = f.trunk();
    let (a, b) = (f.change_on(&t0, "a.txt"), f.change_on(&t0, "b.txt"));
    let base = f.head_op();
    let theirs = f.side(|tx, f| move_in(tx, &f.commit(&b), &f.id(&a)));
    f.move_onto(&a, &f.id(&b));

    let report = f.merge(&base, &theirs, &Landings::default());
    let conflicts = notes(&report).into_iter().filter(|n| matches!(n, Note::ParentConflict { .. })).count();
    assert_eq!(conflicts, 1, "{report:?}");
    let (b_on_a, a_on_b) = (f.commit(&b).parent_ids() == [f.id(&a)], f.commit(&a).parent_ids() == [f.id(&b)]);
    assert!(b_on_a != a_on_b, "exactly one of the moves holds");
    assert_eq!((f.own(&a), f.own(&b)), (paths(&["a.txt"]), paths(&["b.txt"])));
}

/// A parent abandoned since stands in by its own parents, and so does one squashed into its own parent.
#[test]
fn a_parent_abandoned_or_squashed_away_since_resolves_through_its_parents() {
    let f = Fixture::new();
    let t0 = f.trunk();
    let a = f.change_on(&t0, "a.txt");
    let b = f.change_on(&f.id(&a), "b.txt");
    let c = f.change_on(&t0, "c.txt");
    let moved = f.move_onto(&b, &f.id(&c));
    f.abandon(&a);
    f.undo(&moved);
    assert_eq!(f.commit(&b).parent_ids(), std::slice::from_ref(&t0));
    assert_eq!(f.own(&b), paths(&["b.txt"]));

    let p = f.change_on(&t0, "p.txt");
    let q = f.change_on(&f.id(&p), "q.txt");
    let r = f.change_on(&f.id(&q), "r.txt");
    let moved = f.move_onto(&r, &f.id(&c));
    f.squash(&q);
    f.undo(&moved);
    assert_eq!(f.commit(&r).parent_ids(), [f.id(&p)]);
    assert_eq!(f.own(&r), paths(&["r.txt"]));
}

/// A parent split since stands in by its top half.
#[test]
fn a_parent_split_since_resolves_to_its_top_half() {
    let f = Fixture::new();
    let t0 = f.trunk();
    let a = f.change_on(&t0, "a1.txt");
    f.edit(&a, &[("a2.txt", Some("1\n"))]);
    let b = f.change_on(&f.id(&a), "b.txt");
    let c = f.change_on(&t0, "c.txt");
    let moved = f.move_onto(&b, &f.id(&c));
    let (top, _) = f.split(&a, &["a2.txt"]);

    f.undo(&moved);
    assert_eq!(f.commit(&b).parent_ids(), [f.id(&top)]);
    assert_eq!(f.own(&b), paths(&["b.txt"]));
}

/// One side abandoned a change, the other edited it with a child above: the edit outlives the abandon, and the
/// child's move off the abandoned change counts as no move, so it stays on the edited change.
#[test]
fn an_abandon_against_an_edit_with_a_child_above_keeps_the_edit_and_the_child_on_it() {
    let f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a.txt");
    let b = f.change_on(&f.id(&a), "b.txt");
    let base = f.head_op();
    let theirs = f.side(|tx, f| {
        let commit = f.commit(&a);
        save_tree(tx, &commit, f.tree(&commit.tree(), &[("a.txt", Some("2\n"))])).unwrap();
    });
    f.abandon(&a);

    f.merge(&base, &theirs, &Landings::default());
    assert_eq!(f.read(&a, "a.txt").as_deref(), Some("2\n"));
    assert_eq!(f.commit(&b).parent_ids(), [f.id(&a)]);
    assert_eq!((f.own(&a), f.own(&b)), (paths(&["a.txt"]), paths(&["b.txt"])));
}

// Undoing `commit`, `new` and `split`.

/// A copy of `change` in `backend`.
fn copy_of(f: &mut Fixture, backend: &mut MemoryBackend, name: &str, change: &ChangeId) -> CopyId {
    Lanes::new(&mut f.history, backend).create(name, &key(change)).unwrap().0
}

/// Writes `file` in a copy and brings the copy up to date, which saves it into the copy's change.
fn save_in(f: &mut Fixture, backend: &mut MemoryBackend, copy: CopyId, file: &str) {
    let place = f.lane(copy).place;
    backend.outside().write_at_name(&place, file, Some(b"saved\n")).unwrap();
    let report = Lanes::new(&mut f.history, backend).update(copy).unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
}

/// `new` as the command writes it: an empty change on `on`, and the copy moved to it from `from` in the same publish.
fn new_for(f: &Fixture, copy: CopyId, from: &ChangeId, on: &CommitId) -> (ChangeId, String) {
    let writer = f.repo().write(&f.prov).unwrap();
    let mut tx = writer.head.start_transaction();
    let made = f.write(tx.repo_mut(), std::slice::from_ref(on), &[], "");
    record_follow(&mut tx, copy, from, made.change_id());
    let operation = writer.write_operation(tx, "new").unwrap();
    let mut nodes = DiskNodes::new(f.repo().root());
    let mut records = Records::read(&nodes, writer.records()).unwrap();
    let mut lane = records.lanes.lane(&nodes, copy).unwrap().unwrap();
    lane.change = key(made.change_id());
    records.lanes.put_lane(&mut nodes, &lane).unwrap();
    let root = records.write(&mut nodes).unwrap();
    let (repo, _) = writer.publish_with(Some(operation), Some((&mut nodes, root))).unwrap();
    (made.change_id().clone(), repo.unwrap().op_id().hex())
}

/// Undoing `new` after saves folds the new change into the one the copy left and moves the copy back with it, and
/// the next save lands there. Undoing that undo brings the new change and the copy's place in it back.
#[test]
fn undoing_new_folds_the_change_back_with_its_copy_and_a_redo_brings_both_back() {
    let mut f = Fixture::new();
    let p = f.change_on(&f.trunk(), "p.txt");
    let mut backend = MemoryBackend::over(f.history.trees_mut()).unwrap();
    let copy = copy_of(&mut f, &mut backend, "main", &p);
    let (n, new) = new_for(&f, copy, &p, &f.id(&p));
    save_in(&mut f, &mut backend, copy, "one.txt");
    assert_eq!(f.own(&n), paths(&["one.txt"]));

    let undone = f.undo(&new);
    assert_eq!(notes(&undone), [&Note::Folded { into: p.reverse_hex() }]);
    assert!(f.gone(&n));
    assert_eq!(f.own(&p), paths(&["one.txt", "p.txt"]));
    assert_eq!(f.lane(copy).change, key(&p));
    save_in(&mut f, &mut backend, copy, "two.txt");
    assert_eq!(f.own(&p), paths(&["one.txt", "p.txt", "two.txt"]));

    f.undo(&undone.op);
    assert_eq!(f.lane(copy).change, key(&n));
    assert_eq!(f.own(&n), paths(&["one.txt"]));
    assert_eq!(f.own(&p), paths(&["p.txt", "two.txt"]));
}

/// The change stays, with `kept-has-saves`, when another copy follows the change the copy left, and when `new` made
/// it elsewhere than on that change, as from trunk.
#[test]
fn undoing_new_keeps_the_change_when_its_origin_is_shared_or_it_was_made_elsewhere() {
    let mut f = Fixture::new();
    let p = f.change_on(&f.trunk(), "p.txt");
    let mut backend = MemoryBackend::over(f.history.trees_mut()).unwrap();
    let main = copy_of(&mut f, &mut backend, "main", &p);
    copy_of(&mut f, &mut backend, "other", &p);
    let (n, new) = new_for(&f, main, &p, &f.id(&p));
    save_in(&mut f, &mut backend, main, "one.txt");
    assert_eq!(notes(&f.undo(&new)), [&Note::KeptHasSaves]);
    assert_eq!((f.own(&n), f.lane(main).change), (paths(&["one.txt"]), key(&n)));

    let (m, new) = new_for(&f, main, &n, &f.trunk());
    save_in(&mut f, &mut backend, main, "two.txt");
    assert_eq!(notes(&f.undo(&new)), [&Note::KeptHasSaves]);
    assert_eq!((f.own(&m), f.lane(main).change), (paths(&["two.txt"]), key(&m)));
    assert_eq!(f.own(&n), paths(&["one.txt"]));
}

/// Undoing a split folds the top half back into the change it came from.
#[test]
fn undoing_a_split_folds_the_top_half_back() {
    let f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a1.txt");
    f.edit(&a, &[("a2.txt", Some("1\n"))]);
    let (top, split) = f.split(&a, &["a2.txt"]);
    assert_eq!((f.own(&a), f.own(&top)), (paths(&["a1.txt"]), paths(&["a2.txt"])));

    let report = f.undo(&split);
    assert_eq!(notes(&report), [&Note::Folded { into: a.reverse_hex() }]);
    assert!(f.gone(&top));
    assert_eq!(f.own(&a), paths(&["a1.txt", "a2.txt"]));
}

// Walking back, redo, abandoned targets and `--to`.

/// Plain `undo` reverts the actor's newest operation, the next one the operation before it, past the first undo;
/// undoing that second undo redoes what it undid.
#[test]
fn plain_undo_walks_back_past_undos_and_undoing_an_undo_redoes() {
    let f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a.txt");
    f.edit(&a, &[("a.txt", Some("2\n"))]);
    f.edit(&a, &[("a.txt", Some("3\n"))]);

    f.undo_last();
    assert_eq!(f.read(&a, "a.txt").as_deref(), Some("2\n"));
    let second = f.undo_last();
    assert_eq!(f.read(&a, "a.txt").as_deref(), Some("1\n"));
    f.undo(&second.op);
    assert_eq!(f.read(&a, "a.txt").as_deref(), Some("2\n"));
}

/// A change abandoned since the undone operation stays abandoned, with a note.
#[test]
fn an_undo_whose_change_was_abandoned_since_skips_it() {
    let f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a.txt");
    let edit = f.edit(&a, &[("a.txt", Some("2\n"))]);
    f.abandon(&a);
    assert_eq!(notes(&f.undo(&edit)), [&Note::SkippedAbandoned]);
    assert!(f.gone(&a));
}

/// `--to` sets the actor's changes to that state's edge and own patch in new commits, leaves other actors' changes
/// alone, and keeps a change on another actor's parent edited since on that parent as it is now.
#[test]
fn going_back_to_an_operation_takes_the_actors_changes_only_and_shows_no_old_commit() {
    let mut f = Fixture::new();
    let t0 = f.trunk();
    let a = f.change_on(&t0, "a.txt");
    f.prov = actor("b");
    let q = f.change_on(&t0, "q.txt");
    f.prov = actor("a");
    let on_q = f.change_on(&f.id(&q), "r.txt");
    let then = f.head_op();
    let old = f.id(&a);
    f.edit(&a, &[("a.txt", Some("2\n"))]);
    f.edit(&on_q, &[("r.txt", Some("2\n"))]);
    f.prov = actor("b");
    f.edit(&q, &[("q.txt", Some("2\n"))]);
    f.prov = actor("a");

    f.undo_to(&then, false);
    assert_eq!(f.read(&a, "a.txt").as_deref(), Some("1\n"));
    assert_ne!(f.id(&a), old, "a new commit, never the old one shown again");
    assert_eq!(f.read(&q, "q.txt").as_deref(), Some("2\n"), "another actor's change stays");
    assert_eq!(f.commit(&on_q).parent_ids(), [f.id(&q)]);
    assert_eq!((f.own(&on_q), f.read(&on_q, "r.txt").as_deref()), (paths(&["r.txt"]), Some("1\n")));

    f.undo_to(&then, true);
    assert_eq!(f.read(&q, "q.txt").as_deref(), Some("1\n"), "the owner's form takes every actor's changes");
}

// Landings and descriptions.

/// Undoing an edit that landed changes nothing and says so: only a revert takes back what trunk holds.
#[test]
fn undoing_an_edit_that_landed_reports_landed_and_changes_nothing() {
    let mut f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a.txt");
    let edit = f.edit(&a, &[("a.txt", Some("2\n"))]);
    let sent = f.id(&a);
    let landing = f.land(&a);
    assert_eq!(notes(&f.undo_landed(&edit, &landings(landing))), [&Note::Landed]);
    assert_eq!(f.id(&a), sent);
}

/// Undoing a move off a parent that landed since puts the change on the parent's carry, else on its landed commit.
#[test]
fn undoing_a_move_off_a_parent_landed_since_goes_to_its_carry_else_its_landed_commit() {
    for with_carry in [true, false] {
        let mut f = Fixture::new();
        let p = f.change_on(&f.trunk(), "p.txt");
        let b = f.change_on(&f.id(&p), "b.txt");
        let off = f.move_onto(&b, &f.trunk());
        let mut landing = f.land(&p);
        let landed = landed_commit(&landing);
        let carry = with_carry.then(|| f.change_on(&landed, "k.txt"));
        landing.carry = carry.as_ref().map(key);
        f.undo_landed(&off, &landings(landing));
        let expected = carry.map_or(landed, |carry| f.id(&carry));
        assert_eq!(f.commit(&b).parent_ids(), [expected], "with a carry: {with_carry}");
        assert_eq!(f.own(&b), paths(&["b.txt"]));
    }
}

/// A side with saves made after its change landed, merged with the landing: what came after `sent` goes into the
/// carry, and the landed change stays as it was sent.
#[test]
fn a_landed_change_merged_with_a_side_that_saved_later_carries_the_later_saves() {
    let mut f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a.txt");
    let base = f.head_op();
    let theirs = f.side(|tx, f| {
        let commit = f.commit(&a);
        save_tree(tx, &commit, f.tree(&commit.tree(), &[("more.txt", Some("later\n"))])).unwrap();
    });
    let sent = f.id(&a);
    let mut landing = f.land(&a);
    let carry = f.change_on(&landed_commit(&landing), "k.txt");
    landing.carry = Some(key(&carry));

    f.merge(&base, &theirs, &landings(landing));
    assert_eq!(f.own(&carry), paths(&["k.txt", "more.txt"]));
    assert_eq!(f.read(&carry, "more.txt").as_deref(), Some("later\n"));
    assert_eq!(f.id(&a), sent);
}

/// Two descriptions that both moved away from the undone one conflict: the change holds both between markers, says
/// so, and nothing with the markers can reach git.
#[test]
fn an_undo_whose_descriptions_conflict_keeps_both_and_nothing_publishes_it() {
    let f = Fixture::new();
    let a = f.change_on(&f.trunk(), "a.txt");
    let one = f.describe(&a, "one");
    f.describe(&a, "two");

    let report = f.undo(&one);
    assert_eq!(notes(&report), [&Note::DescriptionConflict]);
    let described = f.commit(&a);
    assert!(described.description().contains("two") && described.description().contains("a.txt"));
    let head = f.repo().head().unwrap();
    assert!(f.repo().conflicted_in_history(&head, &described).unwrap().is_some());
}

// Undo keeps later saves and leaves lane entries alone.

/// An undo keeps the saves made after the undone operation, and so does undoing a `--to` after saves; neither
/// changes a lane entry.
#[test]
fn undo_keeps_later_saves_and_changes_no_lane_entry() {
    let mut f = Fixture::new();
    let t0 = f.trunk();
    let (a, b) = (f.change_on(&t0, "a.txt"), f.change_on(&t0, "b.txt"));
    let mut backend = MemoryBackend::over(f.history.trees_mut()).unwrap();
    copy_of(&mut f, &mut backend, "one", &a);
    let two = copy_of(&mut f, &mut backend, "two", &b);
    let moved = f.move_onto(&b, &f.id(&a));
    save_in(&mut f, &mut backend, two, "later.txt");
    let lanes = f.lanes();

    f.undo(&moved);
    assert_eq!(f.commit(&b).parent_ids(), [t0]);
    assert_eq!(f.own(&b), paths(&["b.txt", "later.txt"]));
    assert_eq!(f.lanes(), lanes);

    let then = f.head_op();
    f.edit(&b, &[("b.txt", Some("2\n"))]);
    let to = f.undo_to(&then, false);
    assert_eq!(f.read(&b, "b.txt").as_deref(), Some("1\n"));
    save_in(&mut f, &mut backend, two, "after.txt");
    f.undo(&to.op);
    assert_eq!(f.read(&b, "b.txt").as_deref(), Some("2\n"));
    assert_eq!(f.own(&b), paths(&["after.txt", "b.txt", "later.txt"]));
    assert_eq!(f.lanes().len(), lanes.len());
}

/// Who wrote each change is unknown once the provenance log is lost or cannot be read. An undo of one actor's changes
/// then refuses and names the way that needs no provenance, rather than taking every change for another actor's and
/// reporting success with nothing undone. A store opened again reads the log afresh.
#[test]
fn an_undo_of_one_actors_changes_refuses_while_who_wrote_them_is_unknown() {
    for damage in ["log removed", "a directory in the log's place"] {
        let f = Fixture::new();
        let t0 = f.trunk();
        let before = f.head_op();
        f.change_on(&t0, "a.txt");
        let root = f._dir.path().join("store");
        let log = root.join("provenance.log");
        std::fs::remove_file(&log).unwrap();
        if damage == "a directory in the log's place" {
            std::fs::create_dir(&log).unwrap();
        }

        let repo = Repo::open(&root, &options()).unwrap();
        let head = repo.head().unwrap().op_id().hex();
        let undone = repo.undo_to(&before, false, &Landings::default(), &actor("a"));
        assert!(
            matches!(&undone, Err(crate::Error::Refused(why)) if why.contains("--any-actor")),
            "{damage}: {undone:?}"
        );
        assert_eq!(repo.head().unwrap().op_id().hex(), head, "{damage}: nothing was written");
    }
}

/// A commit after the log was lost writes a log again, and that log does not vouch for what came before it: an undo of
/// one actor's changes still refuses, rather than taking the older changes as someone else's.
#[test]
fn an_undo_of_one_actors_changes_refuses_after_a_commit_wrote_its_lost_log_again() {
    let f = Fixture::new();
    let t0 = f.trunk();
    let before = f.head_op();
    f.change_on(&t0, "a.txt");
    let root = f._dir.path().join("store");
    std::fs::remove_file(root.join("provenance.log")).unwrap();
    f.change_on(&t0, "b.txt");

    let repo = Repo::open(&root, &options()).unwrap();
    let head = repo.head().unwrap().op_id().hex();
    let undone = repo.undo_to(&before, false, &Landings::default(), &actor("a"));
    assert!(matches!(&undone, Err(crate::Error::Refused(why)) if why.contains("--any-actor")), "{undone:?}");
    assert_eq!(repo.head().unwrap().op_id().hex(), head, "nothing was written");
}
