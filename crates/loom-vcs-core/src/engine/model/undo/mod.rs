//! Undo, `undo --to` and the merge of two states, each a merge of changes by the change model: an operation is undone
//! change by change, so what came after it stays. Lane entries, landings and every other record stay outside, except
//! the one lane an undone `commit` or `new` moved, which goes back with its change.
//!
//! Operations say what the model needs to know about them in their attributes: which operation an undo undid, which
//! copy a `commit` or `new` moved from which change, and which change a split made from which.

use std::collections::{HashMap, HashSet};

use futures::StreamExt as _;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::revset::RevsetExpression;
use jj_lib::transaction::Transaction;

use super::versions::{ChangeModel, ChangeNote, Landed, Made, Mode, States};
use super::{Immutable, Provenance, Repo, block_on, only_commit};
use crate::engine::store_git::nodes::DiskNodes;
use crate::error::{EngineContext as _, Error, Result};
use crate::lanes::ids::{self, CopyId};
use crate::lanes::lane::LaneState;
use crate::lanes::records::Records;

/// The operation an undo undid, by id.
const UNDOES: &str = "loom-vcs.undoes";
/// A `commit` or `new` that moved a copy: `<copy> <change before> <change after>`.
const FOLLOWS: &str = "loom-vcs.follows";
/// A split: `<change split> <change made>`, the made change holding the top half. The split command records it.
const SPLIT: &str = "loom-vcs.split";

/// Which operation an undo reverts.
#[derive(Clone, Copy, Debug)]
pub enum UndoTarget<'a> {
    /// The actor's newest operation that is not a save and not undone, walking back past undos.
    Last,
    /// Any operation, an undo among them: undoing an undo is a redo.
    Op(&'a str),
}

/// What an undo, an `undo --to` or a merge of two states did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelReport {
    /// The operation it published.
    pub op: String,
    /// The operation undone, or gone back to.
    pub from: String,
    /// What became of the changes a person or an agent has to hear about.
    pub notes: Vec<ChangeNote>,
}

/// Records on `tx` that a copy moved from one change to another: undoing it folds the new change back.
pub(in crate::engine) fn record_follow(tx: &mut Transaction, copy: CopyId, before: &ChangeId, after: &ChangeId) {
    let value = format!("{} {} {}", copy.0, before.reverse_hex(), after.reverse_hex());
    tx.set_attribute(FOLLOWS.into(), value);
}

impl Repo {
    /// Reverts one operation change by change, keeping every operation after it.
    pub fn undo(&self, target: UndoTarget<'_>, landed: &dyn Landed, provenance: &Provenance) -> Result<ModelReport> {
        let writer = self.write(provenance)?;
        let walked = match target {
            UndoTarget::Last => newest_first(&writer.head, last_undoable(provenance))?,
            UndoTarget::Op(hex) => newest_first(&writer.head, is_op(hex))?,
        };
        let Some((undone, newer)) = walked.split_last() else {
            return Err(match target {
                UndoTarget::Last => Error::NotFound("an operation of this actor to undo".into()),
                UndoTarget::Op(hex) => Error::NotFound(format!("operation {hex}")),
            });
        };
        let [input] = undone.parent_ids() else {
            return Err(Error::Refused(format!("operation {} has no single operation before it", undone.id().hex())));
        };
        let result = self.history_at(undone.id())?;
        let input = self.history_at(input)?;
        let changes = changed_between(&result, &input)?;
        let mut nodes = DiskNodes::new(self.root());
        let mut records = Records::read(&nodes, writer.records())?;
        let made = made_by(undone, &result, &records, &nodes)?;
        let splits = splits(newer);
        let head = writer.head.clone();
        let immutable = Immutable::of(head.as_ref(), self.git_store())?;
        let states = States { base: &result, theirs: &input, ours: &head, immutable, landed, splits, made };
        let changes = mutable(changes, &states)?;
        let mut tx = writer.head.start_transaction();
        tx.set_attribute(UNDOES.into(), undone.id().hex());
        let model = ChangeModel::new(states, Mode::Undo, changes).run(tx.repo_mut())?;
        // The copy the undone operation moved goes back with its change: when the change it moved to was folded into
        // the one it left, or the change it left came back. Recorded like any move, so the undo is undone too.
        let mut lane = None;
        if let Some((copy, before, after)) = follows(undone)
            && (model.folded.iter().any(|(from, _)| *from == after) || model.revived.contains(&before))
            && let Some(mut moved) = records.lanes.lane(&nodes, copy)?
            && moved.change.as_bytes() == after.as_bytes()
        {
            moved.change = ids::ChangeId::new(before.as_bytes())?;
            record_follow(&mut tx, copy, &after, &before);
            lane = Some(moved);
        }
        let operation = writer.write_operation(tx, &format!("undo operation {}", undone.id().hex()))?;
        let root = match lane {
            Some(lane) => {
                records.lanes.put_lane(&mut nodes, &lane)?;
                Some(records.write(&mut nodes)?)
            }
            None => None,
        };
        let (repo, _) = writer.publish_with(Some(operation), root.map(|root| (&mut nodes, root)))?;
        let op = repo.expect("an undo writes an operation").op_id().hex();
        Ok(ModelReport { op, from: undone.id().hex(), notes: model.notes })
    }

    /// Sets each of the actor's changes, or every change with `any_actor`, to its parent edge and own patch at
    /// operation `op_hex`, never to a whole tree or an old commit. Changes abandoned since stay abandoned.
    pub fn undo_to(
        &self,
        op_hex: &str,
        any_actor: bool,
        landed: &dyn Landed,
        provenance: &Provenance,
    ) -> Result<ModelReport> {
        let writer = self.write(provenance)?;
        let walked = newest_first(&writer.head, is_op(op_hex))?;
        let Some((target, newer)) = walked.split_last() else {
            return Err(Error::NotFound(format!("operation {op_hex}")));
        };
        let then = self.history_at(target.id())?;
        let mut changes = changed_between(&writer.head, &then)?;
        if !any_actor {
            let mut ours = HashMap::new();
            for (change, commits) in changes {
                if self.wrote_any(&commits, provenance).map_err(writer_unknown)? {
                    ours.insert(change, commits);
                }
            }
            changes = ours;
        }
        let splits = splits(newer);
        let head = writer.head.clone();
        let immutable = Immutable::of(head.as_ref(), self.git_store())?;
        let states =
            States { base: &head, theirs: &then, ours: &head, immutable, landed, splits, made: HashMap::new() };
        let changes = mutable(changes, &states)?;
        let mut tx = writer.head.start_transaction();
        let model = ChangeModel::new(states, Mode::To, changes).run(tx.repo_mut())?;
        let repo = writer.commit(tx, &format!("undo to operation {op_hex}"))?;
        Ok(ModelReport { op: repo.op_id().hex(), from: op_hex.to_string(), notes: model.notes })
    }

    /// Merges the state at `theirs_hex`, which grew from `base_hex` apart from the store's head, into the head by the
    /// change model: the two-version primitive device sync and op-head merges write through.
    pub fn merge_states(
        &self,
        base_hex: &str,
        theirs_hex: &str,
        landed: &dyn Landed,
        provenance: &Provenance,
    ) -> Result<ModelReport> {
        let writer = self.write(provenance)?;
        let base = self.history_at(&op_id(base_hex)?)?;
        let theirs = self.history_at(&op_id(theirs_hex)?)?;
        let mut changes = changed_between(&theirs, &base)?;
        for (change, commits) in changed_between(&writer.head, &base)? {
            changes.entry(change).or_default().extend(commits);
        }
        let ours_since = newest_first(&writer.head, is_op(base_hex))?;
        let theirs_since = newest_first(&theirs, is_op(base_hex))?;
        let mut splits = splits(&ours_since);
        splits.extend(self::splits(&theirs_since));
        let head = writer.head.clone();
        let immutable = Immutable::of(head.as_ref(), self.git_store())?;
        let states =
            States { base: &base, theirs: &theirs, ours: &head, immutable, landed, splits, made: HashMap::new() };
        let changes = mutable(changes, &states)?;
        let mut tx = writer.head.start_transaction();
        let model = ChangeModel::new(states, Mode::Merge, changes).run(tx.repo_mut())?;
        let repo = writer.commit(tx, &format!("merge operation {theirs_hex}"))?;
        Ok(ModelReport { op: repo.op_id().hex(), from: theirs_hex.to_string(), notes: model.notes })
    }

    /// Whether `provenance` wrote any of `commits`.
    fn wrote_any(&self, commits: &[CommitId], provenance: &Provenance) -> Result<bool> {
        for id in commits {
            if self.wrote_as(id, provenance)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether `provenance` wrote commit `id`: every attribute it names, the commit's writer recorded the same.
    fn wrote_as(&self, id: &CommitId, provenance: &Provenance) -> Result<bool> {
        let writer = self.git_store().provenance(id)?;
        Ok(provenance.iter().all(|(key, value)| writer.get(key) == Some(value)))
    }
}

/// An undo of one actor's changes that cannot read who wrote a change refuses: taking the change for another actor's
/// would leave it as it was and report success.
fn writer_unknown(cause: Error) -> Error {
    Error::Refused(format!(
        "who wrote each change cannot be read ({cause}), so the actor's own changes cannot be told apart; run the \
         undo with --any-actor to set every actor's changes back"
    ))
}

/// The operations from `repo`'s back to the first that `found` accepts, newest first; empty when none does.
fn newest_first(repo: &ReadonlyRepo, mut found: impl FnMut(&Operation) -> bool) -> Result<Vec<Operation>> {
    let mut walk = Box::pin(jj_lib::op_walk::walk_ancestors(std::slice::from_ref(repo.operation())));
    let mut walked = vec![];
    while let Some(op) = block_on(walk.next()) {
        let op = op.ctx("walking the operation log")?;
        let done = found(&op);
        walked.push(op);
        if done {
            return Ok(walked);
        }
    }
    Ok(vec![])
}

/// A walk's test for one operation, by id.
fn is_op(hex: &str) -> impl FnMut(&Operation) -> bool + use<'_> {
    move |op| op.id().hex() == hex
}

/// A walk's test for the operation a plain `undo` takes: the actor's own, not a save, not an undo, and not undone by
/// an undo after it that is itself still in force.
fn last_undoable(provenance: &Provenance) -> impl FnMut(&Operation) -> bool + use<'_> {
    let mut undone = HashSet::new();
    move |op| {
        if undone.contains(op.id()) {
            return false;
        }
        let meta = op.metadata();
        if let Some(target) = meta.attributes.get(UNDOES) {
            undone.extend(op_id(target).ok());
            return false;
        }
        !meta.is_snapshot
            && !op.parent_ids().is_empty()
            && provenance.iter().all(|(key, value)| meta.attributes.get(key) == Some(value))
    }
}

/// The changes whose visible commits differ between two states, with those commits. `newer`'s index must hold
/// `older`'s commits: `older` is an operation before it.
fn changed_between(newer: &ReadonlyRepo, older: &ReadonlyRepo) -> Result<HashMap<ChangeId, Vec<CommitId>>> {
    let new = RevsetExpression::commits(newer.view().heads().iter().cloned().collect()).ancestors();
    let old = RevsetExpression::commits(older.view().heads().iter().cloned().collect()).ancestors();
    let differ = new.minus(&old).union(&old.minus(&new)).evaluate(newer).ctx("finding what changed")?;
    let mut out: HashMap<ChangeId, Vec<CommitId>> = HashMap::new();
    let mut stream = differ.commit_change_ids();
    while let Some(next) = block_on(stream.next()) {
        let (commit, change) = next.ctx("walking what changed")?;
        out.entry(change).or_default().push(commit);
    }
    Ok(out)
}

/// The changes the model may write: ours, or landed (their carries are ours).
fn mutable(changes: HashMap<ChangeId, Vec<CommitId>>, states: &States<'_>) -> Result<Vec<ChangeId>> {
    let mut out = vec![];
    for (change, commits) in changes {
        let mut ours = states.landed.landed(&ids::ChangeId::new(change.as_bytes())?)?.is_some();
        for commit in &commits {
            ours = ours || !states.immutable.contains(commit)?;
        }
        if ours {
            out.push(change);
        }
    }
    Ok(out)
}

/// How each change `op` made goes back: a split's top half folds into the change split; a `commit` or `new` folds into
/// the change its copy followed before, when `op` made it on that change and no other copy that is not archived
/// follows that change now, and the copy has not moved on since. A change made elsewhere, on trunk or on
/// another actor's change, holds no part of the one the copy left.
fn made_by(
    op: &Operation,
    result: &ReadonlyRepo,
    records: &Records,
    nodes: &DiskNodes,
) -> Result<HashMap<ChangeId, Made>> {
    let mut made = HashMap::new();
    if let Some((split, top)) = op.metadata().attributes.get(SPLIT).and_then(|value| pair(value)) {
        made.insert(top, Made::FoldInto(split));
    }
    if let Some((copy, before, after)) = follows(op) {
        let lanes = records.lanes.lanes(nodes)?;
        let follows = |change: &ChangeId, copy_matches: &dyn Fn(CopyId) -> bool| {
            lanes.iter().any(|lane| {
                lane.state != LaneState::Archived
                    && lane.change.as_bytes() == change.as_bytes()
                    && copy_matches(lane.id)
            })
        };
        let moved_on = !follows(&after, &|id| id == copy);
        let shared = follows(&before, &|id| id != copy);
        let made_on = match (only_commit(result, &after)?, only_commit(result, &before)?) {
            (Some(after), Some(before)) => commit_parents(result, &after)?.contains(&before),
            _ => false,
        };
        let keep = moved_on || shared || !made_on;
        made.insert(after, if keep { Made::Keep } else { Made::FoldInto(before) });
    }
    Ok(made)
}

/// The copy `op` moved, and the changes it followed before and after.
fn follows(op: &Operation) -> Option<(CopyId, ChangeId, ChangeId)> {
    let value = op.metadata().attributes.get(FOLLOWS)?;
    let (copy, changes) = value.split_once(' ')?;
    let (before, after) = pair(changes)?;
    Some((CopyId(copy.parse().ok()?), before, after))
}

/// The top half of each change split by `ops`, by the change split; the newest split wins.
fn splits(ops: &[Operation]) -> HashMap<ChangeId, ChangeId> {
    let mut out = HashMap::new();
    for op in ops.iter().rev() {
        if let Some((split, top)) = op.metadata().attributes.get(SPLIT).and_then(|value| pair(value)) {
            out.insert(split, top);
        }
    }
    out
}

fn commit_parents(repo: &ReadonlyRepo, id: &CommitId) -> Result<Vec<CommitId>> {
    Ok(repo.store().get_commit(id).ctx("reading a commit")?.parent_ids().to_vec())
}

fn pair(value: &str) -> Option<(ChangeId, ChangeId)> {
    let (one, two) = value.split_once(' ')?;
    Some((ChangeId::try_from_reverse_hex(one)?, ChangeId::try_from_reverse_hex(two)?))
}

fn op_id(hex: &str) -> Result<OperationId> {
    OperationId::try_from_hex(hex).ok_or_else(|| Error::NotFound(format!("operation {hex}")))
}

#[cfg(test)]
mod tests;
