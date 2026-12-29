//! The lanes engine's history over a store: lanes and changes as the store's one commit point names them.

mod markers;
mod trees;

pub(crate) use self::trees::git_tree_of;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::transaction::Transaction;

use self::trees::JjTrees;
use super::model::{Immutable, Provenance, Repo, apply_capture, save_tree, visible_commits, write_backup};
use super::store_git::head::StoreHead;
use super::store_git::locks::StoreLock;
use super::store_git::nodes::DiskNodes;
use crate::error::EngineContext as _;
use crate::lanes::history::{Carry, ChangeTree, Edit, Head, History, Published, PublisherLock, Trees};
use crate::lanes::ids::{ChangeId, OpId, TreeId};
use crate::lanes::records::Records;
use crate::lanes::trie::NodeStore;
use crate::{Error, Result};

/// The lanes of a store and the changes they follow, published through the store's publisher.
pub struct JjHistory {
    repo: Repo,
    /// Who saves through this history, recorded on every commit it writes.
    provenance: Provenance,
    trees: JjTrees,
    nodes: DiskNodes,
    /// The store lock while a `PublisherLock` from this history holds it.
    publisher: Rc<RefCell<Option<StoreLock>>>,
    /// The history at the operation changes were last looked up at: lane code asks about several at one head.
    loaded: RefCell<Option<(OperationId, Arc<ReadonlyRepo>)>>,
    /// When a wait for the store lock gives up (`History::bound_waits`).
    until: Option<Instant>,
}

impl JjHistory {
    pub fn new(repo: Repo, provenance: Provenance) -> Self {
        let trees = JjTrees::new(repo.jj_store().clone());
        let nodes = DiskNodes::new(repo.root());
        Self { repo, provenance, trees, nodes, publisher: Rc::default(), loaded: RefCell::default(), until: None }
    }

    fn head_of(&self, head: &StoreHead) -> Result<Head> {
        let op = OpId::new(&[&head.version.to_be_bytes()[..], head.op.as_bytes()].concat())?;
        Ok(Head { op, lanes: Records::read(&self.nodes, head.records)?.lanes })
    }

    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    /// The change the store names as `letters` (a change id in its reports), as lane code follows it.
    pub fn change_named(letters: &str) -> Result<ChangeId> {
        let change = jj_lib::backend::ChangeId::try_from_reverse_hex(letters)
            .ok_or_else(|| Error::Refused(format!("{letters:?} is not a change id")))?;
        ChangeId::new(change.as_bytes())
    }

    /// Every capture kept whole because no change could take it, as the head's records name them.
    pub fn backups(&self) -> Result<Vec<TreeId>> {
        let records = Records::read(&self.nodes, self.repo.git_store().head()?.records)?;
        Ok(records.backups(&self.nodes)?.into_iter().map(|(_, tree)| tree).collect())
    }

    /// The history at the operation `at` names.
    fn history_at(&self, at: &Head) -> Result<Arc<ReadonlyRepo>> {
        let op = OperationId::from_bytes(&at.op.as_bytes()[8..]);
        if let Some((loaded, repo)) = &*self.loaded.borrow()
            && *loaded == op
        {
            return Ok(repo.clone());
        }
        let repo = self.repo.history_at(&op)?;
        *self.loaded.borrow_mut() = Some((op, repo.clone()));
        Ok(repo)
    }

    /// Publishes `records` on the head at `version` with what `edit` carries and backs up, under `lock`.
    fn publish_content(
        &mut self,
        lock: &StoreLock,
        version: u64,
        mut records: Records,
        edit: &Edit,
    ) -> Result<StoreHead> {
        let Self { repo, provenance, trees, nodes, .. } = self;
        let moved = || Error::Bug("the head moved under the store lock".into());
        let writer = repo.write_held(lock, version, provenance)?.ok_or_else(moved)?;
        let mut tx = writer.head.start_transaction();
        {
            let immutable = Immutable::of(writer.head.as_ref(), repo.git_store())?;
            for carry in &edit.carries {
                if !carried(trees, &mut tx, &immutable, carry)? {
                    back_up(trees, nodes, &mut tx, &carry.captured, &mut records)?;
                }
            }
        }
        for tree in &edit.backups {
            back_up(trees, nodes, &mut tx, tree, &mut records)?;
        }
        let operation = match tx.repo().has_changes() {
            true => {
                tx.set_is_snapshot(true);
                Some(writer.write_operation(tx, "save")?)
            }
            false => None,
        };
        let root = records.write(nodes)?;
        Ok(writer.publish_with(operation, Some((nodes, root)))?.1)
    }
}

/// Applies one capture to its change's one commit; `false` when the change has none, or several (another store
/// rewrote it, and no version is picked), and a backup must keep it.
fn carried(trees: &JjTrees, tx: &mut Transaction, immutable: &Immutable, carry: &Carry) -> Result<bool> {
    let change = jj_lib::backend::ChangeId::from_bytes(carry.change.as_bytes());
    let visible = visible_commits(tx.repo(), &change)?;
    let [id] = visible.as_slice() else { return Ok(false) };
    if immutable.contains(id)? {
        return Err(Error::Immutable(format!("change {} is not ours to rewrite", change.reverse_hex())));
    }
    let commit = tx.repo().store().get_commit(id).ctx("reading a change")?;
    let tree = apply_capture(&commit.tree(), trees.merged(&carry.base)?, &trees.merged(&carry.captured)?)?;
    if tree.tree_ids() != commit.tree_ids() {
        save_tree(tx.repo_mut(), &commit, tree)?;
    }
    Ok(true)
}

/// Keeps `tree` whole in a commit no view shows, and records it.
fn back_up(
    trees: &JjTrees,
    nodes: &mut DiskNodes,
    tx: &mut Transaction,
    tree: &TreeId,
    records: &mut Records,
) -> Result<()> {
    let commit = write_backup(tx.repo_mut(), trees.merged(tree)?)?;
    records.add_backup(nodes, commit.id().as_bytes(), tree)
}

impl History for JjHistory {
    fn head(&self) -> Result<Head> {
        loop {
            let at = self.repo.git_store().head()?;
            match self.head_of(&at) {
                Err(Error::Stale(_)) if self.repo.git_store().head()?.version != at.version => {}
                head => return head,
            }
        }
    }

    fn bound_waits(&mut self, until: Option<Instant>) {
        self.until = until;
    }

    fn sweep_if_due(&mut self) -> Result<()> {
        if self.publisher.borrow().is_some() {
            return Err(Error::Bug("a sweep waits for the store lock this history holds".into()));
        }
        self.repo.sweep_if_due().map(drop)
    }

    fn change_tree(&self, at: &Head, change: &ChangeId) -> Result<ChangeTree> {
        let repo = self.history_at(at)?;
        let change = jj_lib::backend::ChangeId::from_bytes(change.as_bytes());
        let immutable = Immutable::of(repo.as_ref(), self.repo.git_store())?;
        let id = match visible_commits(repo.as_ref(), &change)?.as_slice() {
            [] => return Ok(ChangeTree::Gone),
            [id] => id.clone(),
            // Legal only for a change another store rewrote (the one-version rule covers ours): no version is picked.
            more => {
                for id in more {
                    if !immutable.contains(id)? {
                        return Err(Error::Bug(format!(
                            "change {} has {} visible commits",
                            change.reverse_hex(),
                            more.len()
                        )));
                    }
                }
                return Ok(ChangeTree::Divergent);
            }
        };
        let tree = self.trees.intern(&repo.store().get_commit(&id).ctx("reading a change")?.tree())?;
        match immutable.contains(&id)? {
            true => Ok(ChangeTree::Immutable(tree)),
            false => Ok(ChangeTree::One(tree)),
        }
    }

    /// A scan of the head's backups. Only a capture made while its change is divergent asks, once per operation
    /// until a person picks a commit.
    fn holds_backup(&self, tree: &TreeId) -> Result<bool> {
        Ok(self.backups()?.contains(tree))
    }

    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published> {
        let version = version_of(base)?;
        let held = self.publisher.clone();
        let held = held.borrow();
        let taken = match held.as_ref() {
            Some(_) => None,
            None => Some(self.repo.lock_store_until(self.until)?),
        };
        let lock = held.as_ref().or(taken.as_ref()).expect("one of the two holds the lock");
        let at = self.repo.git_store().head()?;
        if at.version != version {
            self.nodes.discard_pending();
            return Ok(Published::Moved);
        }
        let mut records = Records::read(&self.nodes, at.records)?;
        records.lanes = edit.lanes;
        let head = match edit.carries.is_empty() && edit.backups.is_empty() {
            true => {
                let root = records.write(&mut self.nodes)?;
                let published =
                    self.repo.git_store().publish(lock, version, None, Some((&mut self.nodes, Some(root))))?;
                published.ok_or_else(|| Error::Bug("the head moved under the store lock".into()))?
            }
            false => self.publish_content(lock, version, records, &edit)?,
        };
        Ok(Published::Done(Box::new(self.head_of(&head)?)))
    }

    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>> {
        if self.publisher.borrow().is_some() {
            return Err(Error::Bug("the publisher lock is held by this history already".into()));
        }
        *self.publisher.borrow_mut() = Some(self.repo.lock_store_until(self.until)?);
        Ok(Box::new(HeldPublisher(self.publisher.clone())))
    }

    fn trees(&self) -> &dyn Trees {
        &self.trees
    }

    fn trees_mut(&mut self) -> &mut dyn Trees {
        &mut self.trees
    }

    fn nodes(&self) -> &dyn NodeStore {
        &self.nodes
    }

    fn nodes_mut(&mut self) -> &mut dyn NodeStore {
        &mut self.nodes
    }
}

/// The store lock held across builds, so this history's next publish cannot lose its compare.
struct HeldPublisher(Rc<RefCell<Option<StoreLock>>>);

impl PublisherLock for HeldPublisher {}

impl Drop for HeldPublisher {
    fn drop(&mut self) {
        self.0.borrow_mut().take();
    }
}

/// The store version a head was read at.
fn version_of(head: &Head) -> Result<u64> {
    let version =
        head.op.as_bytes().first_chunk::<8>().ok_or_else(|| Error::Bug(format!("{:?} is no head", head.op)))?;
    Ok(u64::from_be_bytes(*version))
}

#[cfg(test)]
mod tests;
