//! The lanes engine's history over a store: lanes and changes as the store's one commit point names them.

mod markers;
mod trees;

pub(crate) use self::trees::git_tree_of;

use std::cell::RefCell;
use std::rc::Rc;

use jj_lib::object_id::ObjectId as _;

use self::trees::JjTrees;
use super::model::Repo;
use super::store_git::head::StoreHead;
use super::store_git::locks::StoreLock;
use super::store_git::nodes::DiskNodes;
use crate::lanes::history::{ChangeTree, Edit, Head, History, Published, PublisherLock, Trees};
use crate::lanes::ids::{ChangeId, OpId};
use crate::lanes::records::Records;
use crate::lanes::trie::NodeStore;
use crate::{Error, Result};

/// The lanes of a store and the changes they follow, published through the store's publisher.
pub struct JjHistory {
    repo: Repo,
    trees: JjTrees,
    nodes: DiskNodes,
    /// The store lock while a `PublisherLock` from this history holds it.
    publisher: Rc<RefCell<Option<StoreLock>>>,
}

impl JjHistory {
    pub fn new(repo: Repo) -> Self {
        let trees = JjTrees::new(repo.jj_store().clone());
        let nodes = DiskNodes::new(repo.root());
        Self { repo, trees, nodes, publisher: Rc::default() }
    }

    fn head_of(&self, head: &StoreHead) -> Result<Head> {
        let op = OpId::new(&[&head.version.to_be_bytes()[..], head.op.as_bytes()].concat())?;
        Ok(Head { op, lanes: Records::read(&self.nodes, head.records)?.lanes })
    }

    pub fn repo(&self) -> &Repo {
        &self.repo
    }
}

fn unbuilt<T>() -> Result<T> {
    Err(Error::Unavailable("the lanes engine does not run on a store yet".into()))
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

    fn sweep_if_due(&mut self) -> Result<()> {
        if self.publisher.borrow().is_some() {
            return Err(Error::Bug("a sweep waits for the store lock this history holds".into()));
        }
        self.repo.sweep_if_due().map(drop)
    }

    fn change_tree(&self, _at: &Head, _change: &ChangeId) -> Result<ChangeTree> {
        unbuilt()
    }

    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published> {
        if !edit.carries.is_empty() || !edit.backups.is_empty() {
            return unbuilt();
        }
        let root = Records { lanes: edit.lanes }.write(&mut self.nodes)?;
        let held = self.publisher.borrow();
        let taken = match held.as_ref() {
            Some(_) => None,
            None => Some(self.repo.lock_store()?),
        };
        let lock = held.as_ref().or(taken.as_ref()).expect("one of the two holds the lock");
        let records = Some((&mut self.nodes, Some(root)));
        let published = self.repo.git_store().publish(lock, version_of(base)?, None, records)?;
        drop((taken, held));
        match published {
            Some(head) => Ok(Published::Done(Box::new(self.head_of(&head)?))),
            None => {
                self.nodes.discard_pending();
                Ok(Published::Moved)
            }
        }
    }

    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>> {
        if self.publisher.borrow().is_some() {
            return Err(Error::Bug("the publisher lock is held by this history already".into()));
        }
        *self.publisher.borrow_mut() = Some(self.repo.lock_store()?);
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
