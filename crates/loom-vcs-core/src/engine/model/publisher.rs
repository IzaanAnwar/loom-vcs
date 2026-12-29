//! The publisher: the one path every write takes, under the store lock. It compares the store's head with the one the
//! write was built on, checks the invariants on the transaction before anything of it is written, writes the
//! operation, and hands it with the records to the commit point, which makes it current with one barrier.

use std::ops::Deref;
use std::sync::Arc;

use jj_lib::object_id::ObjectId as _;
use jj_lib::operation::Operation;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::transaction::{Transaction, UnpublishedOperation};

use super::{Provenance, Repo, block_on, invariants};
use crate::engine::op_context::{self, ContextGuard, OperationContext};
use crate::engine::store_git::head::StoreHead;
use crate::engine::store_git::locks::StoreLock;
use crate::engine::store_git::nodes::DiskNodes;
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;
use crate::lanes::trie::NodeId;

/// The store lock a writer holds: its own, or one its caller holds across several writes.
enum Hold<'a> {
    Taken(StoreLock),
    Held(&'a StoreLock),
}

impl Deref for Hold<'_> {
    type Target = StoreLock;

    fn deref(&self) -> &StoreLock {
        match self {
            Hold::Taken(lock) => lock,
            Hold::Held(lock) => lock,
        }
    }
}

/// An operation written after the invariants check passed on its transaction: the only kind `publish` takes, so a
/// write path that would publish an operation the check never saw does not compile.
pub(in crate::engine) struct Checked(UnpublishedOperation);

impl Checked {
    pub(in crate::engine) fn operation(&self) -> &Operation {
        self.0.operation()
    }
}

/// The right to publish an operation, held by one process at a time from reading the newest one to publishing: what is
/// built on an operation that is no longer the newest would undo, for the files of a working copy, what came after it.
/// Reading files and talking to remotes stays outside.
pub(in crate::engine) struct Writer<'a> {
    repo: &'a Repo,
    provenance: &'a Provenance,
    /// The store's head when the lock was taken, which every transaction of this writer starts from.
    base: StoreHead,
    pub(in crate::engine) head: Arc<ReadonlyRepo>,
    lock: Hold<'a>,
    /// Where the keep refs of the commits this writer writes start: a writer dropped unpublished forgets them.
    refs_mark: u64,
    published: bool,
    /// Every commit written meanwhile records this provenance, also those jj restacks on its own.
    _context: ContextGuard,
}

impl Repo {
    /// Takes the right to publish an operation, the only way to do it.
    pub(in crate::engine) fn write<'a>(&'a self, provenance: &'a Provenance) -> Result<Writer<'a>> {
        let lock = Hold::Taken(self.lock_store()?);
        let base = self.store.head()?;
        self.writer(lock, base, provenance)
    }

    /// A writer under a store lock the caller holds, for a write built on the store's head at `version`. `None` when
    /// the head moved since: nothing is loaded or written then.
    pub(in crate::engine) fn write_held<'a>(
        &'a self,
        lock: &'a StoreLock,
        version: u64,
        provenance: &'a Provenance,
    ) -> Result<Option<Writer<'a>>> {
        let base = self.store.head()?;
        if base.version != version {
            return Ok(None);
        }
        self.writer(Hold::Held(lock), base, provenance).map(Some)
    }

    fn writer<'a>(&'a self, lock: Hold<'a>, base: StoreHead, provenance: &'a Provenance) -> Result<Writer<'a>> {
        let _context = op_context::enter(OperationContext { attributes: provenance.clone() });
        let head = self.load_head(&base)?;
        let refs_mark = self.store.refs_mark();
        Ok(Writer { repo: self, provenance, base, head, lock, refs_mark, published: false, _context })
    }
}

impl Writer<'_> {
    /// Writes and publishes a transaction with its provenance.
    pub(in crate::engine) fn commit(self, tx: Transaction, description: &str) -> Result<Arc<ReadonlyRepo>> {
        let operation = self.write_operation(tx, description)?;
        self.publish(operation)
    }

    /// Writes a transaction's operation without publishing it: nothing sees it until `publish`. A transaction that
    /// would break an invariant is refused before anything of it is written.
    pub(in crate::engine) fn write_operation(&self, mut tx: Transaction, description: &str) -> Result<Checked> {
        // The check compares the transaction with the head, so one built on anything else is refused before it.
        if tx.base_repo().op_id() != self.head.op_id() {
            return Err(self.not_from_head());
        }
        for (k, v) in self.provenance {
            tx.set_attribute(k.clone(), v.clone());
        }
        block_on(tx.repo_mut().rebase_descendants()).ctx("rebasing descendants")?;
        invariants::check(&self.head, tx.repo(), self.repo.git_store())?;
        kill_point("tx.write.before");
        block_on(tx.write(description)).ctx("writing the operation").map(Checked)
    }

    /// The records at the head this writer builds on.
    pub(in crate::engine) fn records(&self) -> Option<NodeId> {
        self.base.records
    }

    pub(in crate::engine) fn publish(self, operation: Checked) -> Result<Arc<ReadonlyRepo>> {
        self.publish_with(Some(operation), None).map(|(repo, _)| repo.expect("a content write has an operation"))
    }

    /// Publishes `operation`, a content write, or keeps the head's operation for a records-only one, and moves the
    /// records to `records` when given. Returns the history at the new head when it has an operation, and the head.
    pub(in crate::engine) fn publish_with(
        mut self,
        operation: Option<Checked>,
        records: Option<(&mut DiskNodes, NodeId)>,
    ) -> Result<(Option<Arc<ReadonlyRepo>>, StoreHead)> {
        if let Some(operation) = &operation
            && operation.operation().parent_ids() != [self.base.op.clone()]
        {
            return Err(self.not_from_head());
        }
        kill_point("tx.publish.before");
        let repo = operation.map(|Checked(operation)| operation.leave_unpublished());
        let op = repo.as_ref().map(|repo| repo.op_id());
        let records = records.map(|(nodes, root)| (nodes, Some(root)));
        let store = self.repo.git_store();
        let Some(head) = store.publish(&self.lock, self.base.version, op, records)? else {
            return Err(Error::Bug("the head moved under the store lock".into()));
        };
        self.published = true;
        kill_point("tx.publish.after");
        drop(self);
        store.after_publish();
        Ok((repo, head))
    }

    fn not_from_head(&self) -> Error {
        Error::Bug(format!("a transaction not started from the head ({}) reached the publisher", self.base.op.hex()))
    }
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        if !self.published {
            self.repo.git_store().forget_unpublished(self.refs_mark);
        }
    }
}
