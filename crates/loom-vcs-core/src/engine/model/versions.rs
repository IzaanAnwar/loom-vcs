//! The change model: a change is a parent edge, its own patch (its diff to its parents) and a description. Two
//! versions of a change merge part by part, three-way over a base version, and the parts resolve in order: the edge,
//! after the edges and patches of the changes it names, then the patch onto the merged parents, then the description.
//! Parent movement therefore never enters a change's own diff, and both versions stay the merged commit's
//! predecessors. Undo, `undo --to` and the merge of two states all write through it.

use std::collections::{HashMap, HashSet};

use futures::StreamExt as _;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::commit::Commit;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{MutableRepo, ReadonlyRepo, Repo as _};
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::settings::SignBehavior;

use super::carry::write_unique;
use super::{Immutable, block_on, only_commit};
use crate::error::{EngineContext as _, Error, Result};
use crate::lanes::ids;

/// Where the model reads which changes landed. Landings sit outside undo: an undo over a landed change leaves it
/// landed. The record store implements it.
pub trait Landed {
    /// The change's landing, if it landed.
    fn landed(&self, change: &ids::ChangeId) -> Result<Option<Landing>>;
}

/// A change that reached trunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Landing {
    pub change: ids::ChangeId,
    /// What was pushed; it stays in trunk's history, immutable.
    pub sent: ids::CommitId,
    /// The commit trunk holds for it: `sent` itself, or the host's squash, rebase or merge commit.
    pub landed: ids::CommitId,
    /// The change that took the work saved after `sent`, if there was any.
    pub carry: Option<ids::ChangeId>,
}

/// How the three versions of a change relate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::engine) enum Mode {
    /// Base is what an operation made, theirs what it started from, ours the store now: the operation's inverse. A
    /// change abandoned since stays abandoned; one the operation abandoned comes back with its old content.
    Undo,
    /// Base and theirs are the store now and at an earlier operation: each change goes back to theirs, and one
    /// abandoned since stays abandoned.
    To,
    /// Ours and theirs grew from base apart. An edit outlives an abandon on the other side.
    Merge,
}

/// What became of a change that needs a person or an agent to know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Note {
    /// Abandoned since; left abandoned.
    SkippedAbandoned,
    /// Made by the undone operation and saved into since, so kept; abandoning it is the caller's choice.
    KeptHasSaves,
    /// Its undone part reached trunk; only a revert takes it back.
    Landed,
    /// Both sides moved it to different parents, or the merged parents would make a cycle: it keeps its own parents
    /// and each side's parents are an option.
    ParentConflict { ours: Vec<String>, theirs: Vec<String> },
    /// The descriptions conflict; the change holds both between markers until one is chosen.
    DescriptionConflict,
    /// Folded into the change (by its letters) it came from.
    Folded { into: String },
}

/// A change and what became of it, by the change's letters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeNote {
    pub change: String,
    pub note: Note,
}

/// How a change the undone operation made goes back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::engine) enum Made {
    /// Into the change it was made from: the bottom half of a split, or the change a copy followed before.
    FoldInto(ChangeId),
    /// A copy followed another change before, but folding back would take that change from someone: kept.
    Keep,
}

/// The three states a merge reads, and what it may and may not rewrite.
pub(in crate::engine) struct States<'a> {
    pub base: &'a ReadonlyRepo,
    pub theirs: &'a ReadonlyRepo,
    pub ours: &'a ReadonlyRepo,
    pub immutable: Immutable<'a>,
    pub landed: &'a dyn Landed,
    /// The top half of each change split after base, by the change split: what a parent edge on it now means.
    pub splits: HashMap<ChangeId, ChangeId>,
    /// How each change the undone operation made goes back; empty for any other merge.
    pub made: HashMap<ChangeId, Made>,
}

/// One parent as the model compares it: a change of ours by its change id, or an immutable commit as itself. `seen`
/// is the commit the side's edge names, where a change abandoned since is followed to its own parents.
#[derive(Clone, Debug)]
struct Parent {
    change: Option<ChangeId>,
    seen: CommitId,
}

impl PartialEq for Parent {
    fn eq(&self, other: &Self) -> bool {
        match (&self.change, &other.change) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.seen == other.seen,
            _ => false,
        }
    }
}

/// A version of a change: its commit and the tree of its parents, which its own patch is relative to.
struct Version {
    commit: Commit,
    parents: MergedTree,
}

/// Where a parent stands in the merged state.
enum Resolved {
    At(Vec<CommitId>),
    /// The parent's own merge is under way below this change: the edge closes a cycle.
    Cycle,
}

/// Merges changes by the model into a transaction, each at most once, parents before children.
pub(in crate::engine) struct ChangeModel<'a> {
    states: States<'a>,
    mode: Mode,
    /// The changes to merge, not merged yet.
    pending: HashSet<ChangeId>,
    running: HashSet<ChangeId>,
    /// The commit each merged change has in the transaction now, `None` once abandoned: jj shows a rewritten commit
    /// beside its new version until the transaction restacks, so the view cannot say.
    merged: HashMap<ChangeId, Option<CommitId>>,
    folded: Vec<(ChangeId, ChangeId)>,
    revived: Vec<ChangeId>,
    notes: Vec<ChangeNote>,
}

/// What a merge did beyond its commits.
pub(in crate::engine) struct Merged {
    /// Changes folded into another, as `(folded, into)`: a copy that followed one may follow the other now.
    pub(in crate::engine) folded: Vec<(ChangeId, ChangeId)>,
    /// Changes that had no visible commit and have one again.
    pub(in crate::engine) revived: Vec<ChangeId>,
    pub(in crate::engine) notes: Vec<ChangeNote>,
}

impl<'a> ChangeModel<'a> {
    pub(in crate::engine) fn new(states: States<'a>, mode: Mode, changes: impl IntoIterator<Item = ChangeId>) -> Self {
        Self {
            states,
            mode,
            pending: changes.into_iter().collect(),
            running: HashSet::new(),
            merged: HashMap::new(),
            folded: vec![],
            revived: vec![],
            notes: vec![],
        }
    }

    /// Merges every change into `tx`. Descendants the merge did not name are restacked when the transaction is
    /// written.
    pub(in crate::engine) fn run(mut self, tx: &mut MutableRepo) -> Result<Merged> {
        let mut order: Vec<ChangeId> = self.pending.iter().cloned().collect();
        order.sort();
        for change in order {
            self.merge(tx, &change)?;
        }
        Ok(Merged { folded: self.folded, revived: self.revived, notes: self.notes })
    }

    fn note(&mut self, change: &ChangeId, note: Note) {
        self.notes.push(ChangeNote { change: change.reverse_hex(), note });
    }

    fn merge(&mut self, tx: &mut MutableRepo, change: &ChangeId) -> Result<()> {
        if !self.pending.remove(change) {
            return Ok(());
        }
        self.running.insert(change.clone());
        let result = self.merge_versions(tx, change);
        self.running.remove(change);
        result
    }

    /// The change's commit in the transaction: its merged one, or the store's for a change not merged here.
    fn current(&self, change: &ChangeId) -> Result<Option<CommitId>> {
        match self.merged.get(change) {
            Some(merged) => Ok(merged.clone()),
            None => only_commit(self.states.ours, change),
        }
    }

    fn rewritten(&mut self, change: &ChangeId, commit: Option<&Commit>) {
        self.merged.insert(change.clone(), commit.map(|commit| commit.id().clone()));
    }

    fn merge_versions(&mut self, tx: &mut MutableRepo, change: &ChangeId) -> Result<()> {
        let base = version_in(self.states.base, change)?;
        let theirs = version_in(self.states.theirs, change)?;
        let ours = self.current(change)?.map(|id| commit(tx, &id)).transpose()?;
        if let Some(landing) = self.landing(change)? {
            return self.merge_landed(tx, change, &landing, base.as_ref(), theirs.as_ref());
        }
        match (base, ours, theirs) {
            (_, None, None) | (None, Some(_), None) => Ok(()),
            (base, None, Some(theirs)) => {
                let comes_back = match self.mode {
                    Mode::Undo => base.is_none(),
                    Mode::To => false,
                    Mode::Merge => self.edited(self.states.theirs, base.as_ref(), &theirs)?,
                };
                match comes_back {
                    true => self.write(tx, change, base.as_ref(), None, &theirs),
                    false if self.mode == Mode::Merge => Ok(()),
                    false => {
                        self.note(change, Note::SkippedAbandoned);
                        Ok(())
                    }
                }
            }
            (Some(base), Some(ours), None) => match self.mode {
                Mode::Undo | Mode::To => self.made(tx, change, &base, &ours),
                Mode::Merge => {
                    if !self.edited(self.states.ours, Some(&base), &ours)? {
                        tx.record_abandoned_commit(&ours);
                    }
                    Ok(())
                }
            },
            (base, Some(ours), Some(theirs)) => self.write(tx, change, base.as_ref(), Some(&ours), &theirs),
        }
    }

    /// Whether `version`, as `side` holds it, edits the change past `base`: a patch or description of its own, not only
    /// a restack. With no base, everything in it is an edit.
    fn edited(&self, side: &ReadonlyRepo, base: Option<&Commit>, version: &Commit) -> Result<bool> {
        let Some(base) = base else { return Ok(true) };
        let base = Version::of(base, self.states.base)?;
        let version = Version::of(version, side)?;
        Ok(base.commit.description() != version.commit.description()
            || rebased(&version, &base.parents)?.tree_ids() != base.commit.tree_ids())
    }

    /// The change's landing, in the engine's ids.
    fn landing(&self, change: &ChangeId) -> Result<Option<JjLanding>> {
        let key = ids::ChangeId::new(change.as_bytes())?;
        let Some(landing) = self.states.landed.landed(&key)? else { return Ok(None) };
        Ok(Some(JjLanding {
            sent: CommitId::new(landing.sent.as_bytes().to_vec()),
            landed: CommitId::new(landing.landed.as_bytes().to_vec()),
            carry: landing.carry.map(|carry| ChangeId::new(carry.as_bytes().to_vec())),
        }))
    }

    /// A landed change stays landed. Only what came after `sent` can still change, and it goes into the carry;
    /// a version trunk already holds is `landed`, and only a revert takes it back.
    fn merge_landed(
        &mut self,
        tx: &mut MutableRepo,
        change: &ChangeId,
        landing: &JjLanding,
        base: Option<&Commit>,
        theirs: Option<&Commit>,
    ) -> Result<()> {
        let Some(theirs) = theirs else { return Ok(()) };
        let sent = commit(tx, &landing.sent)?;
        // The version whose place in trunk's history decides: what the undone operation made, else the one to take.
        let decides = match (self.mode, base) {
            (Mode::Undo, Some(base)) => base,
            (Mode::Undo, None) => return Ok(()),
            (Mode::To | Mode::Merge, _) => theirs,
        };
        if self.reached_trunk(decides, &sent)? {
            if self.mode != Mode::Merge {
                self.note(change, Note::Landed);
            }
            return Ok(());
        }
        let carry = landing.carry.as_ref().map(|carry| self.current(carry)).transpose()?.flatten();
        let Some(carry) = carry else {
            self.note(change, Note::Landed);
            return Ok(());
        };
        let carry = commit(tx, &carry)?;
        // The carry is what came after `sent`, on the landed commit: an undo adds its inverse three-way, a merge adds
        // the other side's part after `sent`, and `--to` makes it the target's part after `sent`.
        let terms = match (self.mode, base) {
            (Mode::Undo, Some(base)) => {
                vec![(carry.tree(), "carry"), (base.tree(), "undone"), (theirs.tree(), "before")]
            }
            (Mode::To, _) => {
                let on = Version::of(&carry, self.states.ours)?.parents;
                vec![(on, "landed"), (sent.tree(), "sent"), (theirs.tree(), "target")]
            }
            _ => vec![(carry.tree(), "carry"), (sent.tree(), "sent"), (theirs.tree(), "theirs")],
        };
        let tree = merge_trees(terms)?;
        if tree.tree_ids() == carry.tree_ids() {
            return Ok(());
        }
        let builder = block_on(tx.rewrite_commit(&carry))
            .set_tree(tree)
            .set_predecessors(vec![carry.id().clone(), theirs.id().clone()])
            .set_sign_behavior(SignBehavior::Drop)
            .detach();
        let carried = block_on(write_unique(tx, builder)).ctx("carrying past a landing")?;
        self.rewritten(carried.change_id(), Some(&carried));
        Ok(())
    }

    /// Whether `version` is `sent` or an earlier version of it: then it is in trunk's history.
    fn reached_trunk(&self, version: &Commit, sent: &Commit) -> Result<bool> {
        if version.id() == sent.id() {
            return Ok(true);
        }
        let mut walk =
            Box::pin(jj_lib::evolution::walk_predecessors(self.states.ours, std::slice::from_ref(sent.id())));
        while let Some(entry) = block_on(walk.next()) {
            let entry = entry.map_err(|err| Error::Bug(format!("walking a change's versions: {err}")))?;
            if entry.commit.id() == version.id() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A change the undone operation made, or one made since the state `--to` goes back to: folded back where it came
    /// from, abandoned when nothing was saved into it since and nothing sits on it, or kept with
    /// `kept-has-saves`.
    fn made(&mut self, tx: &mut MutableRepo, change: &ChangeId, base: &Commit, ours: &Commit) -> Result<()> {
        match self.states.made.get(change).cloned() {
            Some(Made::FoldInto(into)) => return self.fold(tx, change, &into, ours),
            Some(Made::Keep) => {
                self.note(change, Note::KeptHasSaves);
                return Ok(());
            }
            None => {}
        }
        let saved_since = match self.mode {
            Mode::To => !own_patch_is_empty(&Version::of(ours, self.states.ours)?) || !ours.description().is_empty(),
            Mode::Undo | Mode::Merge => self.edited(self.states.ours, Some(base), ours)?,
        };
        let childless = self.states.ours.view().heads().contains(ours.id());
        match childless && !saved_since {
            true => {
                tx.record_abandoned_commit(ours);
                self.rewritten(change, None);
            }
            false => self.note(change, Note::KeptHasSaves),
        }
        Ok(())
    }

    /// Folds `change`'s own patch, with every save made into it since, into `into` and abandons it: what is above it
    /// moves onto the folded change. Refused with `kept-has-saves` when `into` is gone or not ours to rewrite.
    fn fold(&mut self, tx: &mut MutableRepo, change: &ChangeId, into: &ChangeId, ours: &Commit) -> Result<()> {
        self.merge(tx, into)?;
        let target = match self.current(into)? {
            Some(id) if !self.states.immutable.contains(&id)? => commit(tx, &id)?,
            _ => {
                self.note(change, Note::KeptHasSaves);
                return Ok(());
            }
        };
        let made = Version::of(ours, self.states.ours)?;
        let tree = merge_trees(vec![(target.tree(), "into"), (made.parents, "made on"), (ours.tree(), "made")])?;
        let builder = block_on(tx.rewrite_commit(&target))
            .set_tree(tree)
            .set_predecessors(vec![target.id().clone(), ours.id().clone()])
            .set_sign_behavior(SignBehavior::Drop)
            .detach();
        let folded = block_on(write_unique(tx, builder)).ctx("folding a change back")?;
        tx.record_abandoned_commit_with_parents(ours.id().clone(), fold_parents(ours, &target, &folded));
        self.rewritten(into, Some(&folded));
        self.rewritten(change, None);
        self.folded.push((change.clone(), into.clone()));
        self.note(change, Note::Folded { into: into.reverse_hex() });
        Ok(())
    }

    /// Writes the merge of `theirs` with `ours` over `base`; with no `ours`, the change comes back from `theirs`.
    fn write(
        &mut self,
        tx: &mut MutableRepo,
        change: &ChangeId,
        base: Option<&Commit>,
        ours: Option<&Commit>,
        theirs: &Commit,
    ) -> Result<()> {
        let parents = self.merged_parents(tx, change, base, ours, theirs)?;
        let parent_commits = parents.iter().map(|id| commit(tx, id)).collect::<Result<Vec<_>>>()?;
        let onto = block_on(merge_commit_trees(tx, &parent_commits)).ctx("merging parent trees")?;
        let base_v = base.map(|base| Version::of(base, self.states.base)).transpose()?;
        let ours_v = ours.map(|ours| Version::of(ours, self.states.ours)).transpose()?;
        let theirs_v = Version::of(theirs, self.states.theirs)?;
        let tree = patch(&onto, base_v.as_ref(), ours_v.as_ref(), &theirs_v)?;
        let (description, conflicted) =
            description(base.map(Commit::description), ours.map(Commit::description), theirs.description());
        if conflicted {
            self.note(change, Note::DescriptionConflict);
        }
        let builder = match ours {
            Some(ours) => {
                if ours.parent_ids() == parents.as_slice()
                    && ours.tree_ids() == tree.tree_ids()
                    && ours.description() == description
                {
                    return Ok(());
                }
                block_on(tx.rewrite_commit(ours))
                    .set_parents(parents)
                    .set_tree(tree)
                    .set_description(description)
                    .set_predecessors(vec![ours.id().clone(), theirs.id().clone()])
            }
            None => tx
                .new_commit(parents, tree)
                .set_change_id(change.clone())
                .set_description(description)
                .set_author(theirs.author().clone())
                .set_predecessors(vec![theirs.id().clone()]),
        };
        let builder = builder.set_sign_behavior(SignBehavior::Drop).detach();
        let written = block_on(write_unique(tx, builder)).ctx("merging two versions of a change")?;
        if ours.is_none() {
            self.revived.push(change.clone());
        }
        self.rewritten(change, Some(&written));
        Ok(())
    }

    /// The parents the merged version sits on: the edges merged slot by slot, each resolved in the merged state. Both
    /// sides moved, or a cycle, keep ours and note `parent-conflict`.
    fn merged_parents(
        &mut self,
        tx: &mut MutableRepo,
        change: &ChangeId,
        base: Option<&Commit>,
        ours: Option<&Commit>,
        theirs: &Commit,
    ) -> Result<Vec<CommitId>> {
        let theirs_edge = self.edge(self.states.theirs, theirs)?;
        let Some(ours) = ours else {
            return self.resolve_edge(tx, &theirs_edge)?.ok_or_else(|| cycle(change));
        };
        let ours_edge = self.edge(self.states.ours, ours)?;
        let base_edge = base.map(|base| self.edge(self.states.base, base)).transpose()?;
        let merged = match &base_edge {
            Some(base_edge) => {
                let ours_edge = self.unmoved(self.states.ours, &ours_edge, base_edge, &theirs_edge)?;
                let theirs_edge = self.unmoved(self.states.theirs, &theirs_edge, base_edge, &ours_edge)?;
                let base_edge = self.unmoved(self.states.base, base_edge, &theirs_edge, &ours_edge)?;
                merge_edges(&base_edge, &ours_edge, &theirs_edge)
            }
            None if ours_edge == theirs_edge => Some(ours_edge.clone()),
            None => None,
        };
        let resolved = match &merged {
            Some(edge) => self.resolve_edge(tx, edge)?,
            None => None,
        };
        // A parent whose merge is under way below this change moved onto this change's line; if this change kept its
        // edge, the cycle is that parent's to report, and the restack moves this change after it.
        if resolved.is_none() && merged.as_deref() == Some(ours_edge.as_slice()) {
            return Ok(ours.parent_ids().to_vec());
        }
        let resolved = match resolved {
            Some(parents) if !any_descends(tx, &parents, ours.id())? => Some(parents),
            _ => None,
        };
        match resolved {
            Some(parents) => Ok(parents),
            None => {
                self.note(change, Note::ParentConflict { ours: hexes(&ours_edge), theirs: hexes(&theirs_edge) });
                Ok(ours.parent_ids().to_vec())
            }
        }
    }

    /// A version's parents as the model compares them: changes of ours by id, immutable commits as themselves. A
    /// landed change stays a change, so a parent edge on it can follow it to its carry.
    fn edge(&self, repo: &ReadonlyRepo, version: &Commit) -> Result<Vec<Parent>> {
        version.parent_ids().iter().map(|id| self.parent(repo, id)).collect()
    }

    fn parent(&self, repo: &ReadonlyRepo, id: &CommitId) -> Result<Parent> {
        if id == repo.store().root_commit_id() {
            return Ok(Parent { change: None, seen: id.clone() });
        }
        let parent = commit(repo, id)?;
        let change = parent.change_id().clone();
        let mutable = self.landing(&change)?.is_some() || !self.states.immutable.contains(id)?;
        Ok(Parent { change: mutable.then_some(change), seen: id.clone() })
    }

    /// `edge` as `side` would have kept it but for an abandon, split or landing of a parent the other edges still
    /// name: such a move counts as no move.
    fn unmoved(&self, side: &ReadonlyRepo, edge: &[Parent], one: &[Parent], other: &[Parent]) -> Result<Vec<Parent>> {
        let mut out = edge.to_vec();
        for (slot, parent) in out.iter_mut().enumerate() {
            for named in [one.get(slot), other.get(slot)].into_iter().flatten() {
                if named != parent && self.stands_in(side, named, parent)? {
                    *parent = named.clone();
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Whether `side` put `parent` where `named` was only because `named` left: abandoned there (its own parents take
    /// its place), split there (its top half does), or landed (its carry or landed commit does).
    fn stands_in(&self, side: &ReadonlyRepo, named: &Parent, parent: &Parent) -> Result<bool> {
        let Some(change) = &named.change else { return Ok(false) };
        if let Some(landing) = self.landing(change)? {
            let carry = landing.carry.as_ref();
            return Ok(parent.change.as_ref().is_some_and(|p| Some(p) == carry)
                || parent.seen == landing.landed
                || parent.seen == landing.sent);
        }
        if let Some(top) = self.states.splits.get(change) {
            return Ok(parent.change.as_ref() == Some(top));
        }
        if !abandoned_in(side, change)? {
            return Ok(false);
        }
        Ok(self.abandoned_onto(side, &named.seen)?.contains(parent))
    }

    /// Where the parents of an abandoned `version` stand in `side`, following parents abandoned there too.
    fn abandoned_onto(&self, side: &ReadonlyRepo, version: &CommitId) -> Result<Vec<Parent>> {
        let mut out = vec![];
        for parent in self.edge(side, &commit(side, version)?)? {
            match &parent.change {
                Some(change) if abandoned_in(side, change)? && self.landing(change)?.is_none() => {
                    out.extend(self.abandoned_onto(side, &parent.seen)?);
                }
                _ => out.push(parent),
            }
        }
        Ok(out)
    }

    /// The commits an edge stands for in the merged state, each parent merged first. `None` when one closes a cycle.
    fn resolve_edge(&mut self, tx: &mut MutableRepo, edge: &[Parent]) -> Result<Option<Vec<CommitId>>> {
        let mut out = vec![];
        for parent in edge {
            match self.resolve(tx, parent)? {
                Resolved::At(ids) => out.extend(ids),
                Resolved::Cycle => return Ok(None),
            }
        }
        out.dedup();
        Ok(Some(out))
    }

    /// Where a parent stands in the merged state: an immutable commit stays itself; a landed change is its carry, else
    /// its landed commit; a split change is its top half; a live change is its commit; an abandoned change is where
    /// its own parents stand.
    fn resolve(&mut self, tx: &mut MutableRepo, parent: &Parent) -> Result<Resolved> {
        let Some(change) = &parent.change else { return Ok(Resolved::At(vec![parent.seen.clone()])) };
        if self.running.contains(change) {
            return Ok(Resolved::Cycle);
        }
        self.merge(tx, change)?;
        if let Some(landing) = self.landing(change)? {
            let carry = match &landing.carry {
                Some(carry) => {
                    self.merge(tx, carry)?;
                    self.current(carry)?
                }
                None => None,
            };
            return Ok(Resolved::At(vec![carry.unwrap_or(landing.landed)]));
        }
        let top = self.states.splits.get(change).cloned();
        if let Some(top) = top {
            self.merge(tx, &top)?;
            if let Some(id) = self.current(&top)? {
                return Ok(Resolved::At(vec![id]));
            }
        }
        if let Some(id) = self.current(change)? {
            return Ok(Resolved::At(vec![id]));
        }
        let mut out = vec![];
        let gone = commit(tx, &parent.seen)?;
        for id in gone.parent_ids() {
            let grandparent = self.parent(self.states.ours, id)?;
            match self.resolve(tx, &grandparent)? {
                Resolved::At(ids) => out.extend(ids),
                Resolved::Cycle => return Ok(Resolved::Cycle),
            }
        }
        Ok(Resolved::At(out))
    }
}

struct JjLanding {
    sent: CommitId,
    landed: CommitId,
    carry: Option<ChangeId>,
}

impl Version {
    /// `commit` with its parents' tree as `side` merges them.
    fn of(commit: &Commit, side: &ReadonlyRepo) -> Result<Self> {
        let parents = block_on(commit.parent_tree(side.index())).ctx("reading a change's parent tree")?;
        Ok(Self { commit: commit.clone(), parents })
    }
}

/// The edges merged slot by slot: a side equal to base takes the other; both moved apart is `None`. A two-parent
/// edge is a set, merged per element when every side has the same number of parents.
fn merge_edges(base: &[Parent], ours: &[Parent], theirs: &[Parent]) -> Option<Vec<Parent>> {
    if ours == base || ours == theirs {
        return Some(theirs.to_vec());
    }
    if theirs == base {
        return Some(ours.to_vec());
    }
    if base.len() < 2 || ours.len() != base.len() || theirs.len() != base.len() {
        return None;
    }
    base.iter()
        .zip(ours)
        .zip(theirs)
        .map(|((b, o), t)| merge_edges(std::slice::from_ref(b), std::slice::from_ref(o), std::slice::from_ref(t)))
        .map(|slot| slot.map(|mut slot| slot.remove(0)))
        .collect()
}

/// The merged tree on `onto`: each version's own patch moved onto it, then merged three-way. A side whose patch is
/// base's (only restacked) adds nothing, so the other side's patch goes on whole.
fn patch(onto: &MergedTree, base: Option<&Version>, ours: Option<&Version>, theirs: &Version) -> Result<MergedTree> {
    let Some(ours) = ours else { return rebased(theirs, onto) };
    let Some(base) = base else {
        return merge_trees(vec![
            (onto.clone(), "parents"),
            (ours.parents.clone(), "ours' parents"),
            (ours.commit.tree(), "ours"),
            (theirs.parents.clone(), "theirs' parents"),
            (theirs.commit.tree(), "theirs"),
        ]);
    };
    let unchanged =
        |side: &Version| -> Result<bool> { Ok(rebased(side, &base.parents)?.tree_ids() == base.commit.tree_ids()) };
    if unchanged(ours)? {
        return rebased(theirs, onto);
    }
    if unchanged(theirs)? {
        return rebased(ours, onto);
    }
    merge_trees(vec![
        (onto.clone(), "parents"),
        (ours.parents.clone(), "ours' parents"),
        (ours.commit.tree(), "ours"),
        (theirs.parents.clone(), "theirs' parents"),
        (theirs.commit.tree(), "theirs"),
        (base.commit.tree(), "base"),
        (base.parents.clone(), "base's parents"),
    ])
}

fn own_patch_is_empty(version: &Version) -> bool {
    version.parents.tree_ids() == version.commit.tree_ids()
}

/// `version`'s own patch on `onto`.
fn rebased(version: &Version, onto: &MergedTree) -> Result<MergedTree> {
    if version.parents.tree_ids() == onto.tree_ids() {
        return Ok(version.commit.tree());
    }
    merge_trees(vec![(onto.clone(), "onto"), (version.parents.clone(), "parents"), (version.commit.tree(), "version")])
}

/// Adds the even terms and takes away the odd ones; where they do not cancel, the result keeps a conflict as data.
fn merge_trees(terms: Vec<(MergedTree, &str)>) -> Result<MergedTree> {
    let terms: Vec<(MergedTree, String)> = terms.into_iter().map(|(tree, label)| (tree, label.to_string())).collect();
    block_on(MergedTree::merge(Merge::from_vec(terms))).ctx("merging trees")
}

/// The descriptions merged three-way, and whether they conflict: both texts are then kept between markers.
pub(in crate::engine) fn description(base: Option<&str>, ours: Option<&str>, theirs: &str) -> (String, bool) {
    let Some(ours) = ours else { return (theirs.to_string(), false) };
    if ours == theirs || base == Some(theirs) {
        return (ours.to_string(), false);
    }
    if base == Some(ours) {
        return (theirs.to_string(), false);
    }
    let base = base.map(|base| format!("{BASE_MARKER}\n{}", with_newline(base))).unwrap_or_default();
    let text =
        format!("{OURS_MARKER}\n{}{base}{SPLIT_MARKER}\n{}{THEIRS_MARKER}\n", with_newline(ours), with_newline(theirs));
    (text, true)
}

const OURS_MARKER: &str = "<<<<<<< ours";
const BASE_MARKER: &str = "||||||| base";
const SPLIT_MARKER: &str = "=======";
const THEIRS_MARKER: &str = ">>>>>>> theirs";

/// The pattern a description with a conflict matches: a publish or landing refuses until it is resolved.
pub(in crate::engine) const DESCRIPTION_CONFLICT: &str = r"(?m)^<<<<<<< ours$[\s\S]*^>>>>>>> theirs$";

fn with_newline(text: &str) -> String {
    match text.ends_with('\n') || text.is_empty() {
        true => text.to_string(),
        false => format!("{text}\n"),
    }
}

/// What is above a folded change goes onto the change it folded into, when it sat on it; otherwise onto its parents.
fn fold_parents(made: &Commit, into: &Commit, folded: &Commit) -> Vec<CommitId> {
    made.parent_ids()
        .iter()
        .map(|id| match id == into.id() {
            true => folded.id().clone(),
            false => id.clone(),
        })
        .collect()
}

/// Whether `side` held a version of `change` and shows none now. A change `side` never held (made later, or on the
/// other side) was not abandoned there.
fn abandoned_in(side: &ReadonlyRepo, change: &ChangeId) -> Result<bool> {
    let targets = block_on(side.resolve_change_id(change)).ctx("looking up a change")?;
    let held = targets.is_some_and(|targets| !targets.targets.is_empty());
    Ok(held && only_commit(side, change)?.is_none())
}

fn version_in(repo: &ReadonlyRepo, change: &ChangeId) -> Result<Option<Commit>> {
    only_commit(repo, change)?.map(|id| commit(repo, &id)).transpose()
}

fn commit(repo: &dyn jj_lib::repo::Repo, id: &CommitId) -> Result<Commit> {
    repo.store().get_commit(id).ctx("reading a commit")
}

/// Whether any of `ids` descends from `of`. An index that cannot be read is an error, never "no": a parent taken for
/// one that does not descend would make a cycle.
fn any_descends(tx: &MutableRepo, ids: &[CommitId], of: &CommitId) -> Result<bool> {
    for id in ids {
        if block_on(tx.index().is_ancestor(of, id)).ctx("reading the commit index")? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn hexes(edge: &[Parent]) -> Vec<String> {
    edge.iter()
        .map(|parent| match &parent.change {
            Some(change) => change.reverse_hex(),
            None => parent.seen.hex(),
        })
        .collect()
}

fn cycle(change: &ChangeId) -> Error {
    Error::Bug(format!("change {} came back onto itself", change.reverse_hex()))
}
