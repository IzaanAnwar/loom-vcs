//! The lanes engine's history over a store: lanes and changes as the store's one commit point names them.

mod markers;
mod trees;

use jj_lib::object_id::ObjectId as _;

use self::trees::JjTrees;
use super::model::Repo;
use super::store_git::head::StoreHead;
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
}

impl JjHistory {
    pub fn new(repo: Repo) -> Self {
        let trees = JjTrees::new(repo.jj_store().clone());
        let nodes = DiskNodes::new(repo.root());
        Self { repo, trees, nodes }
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
        self.head_of(&self.repo.git_store().head()?)
    }

    fn change_tree(&self, _at: &Head, _change: &ChangeId) -> Result<ChangeTree> {
        unbuilt()
    }

    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published> {
        if !edit.carries.is_empty() || !edit.backups.is_empty() {
            return unbuilt();
        }
        let root = Records { lanes: edit.lanes }.write(&mut self.nodes)?;
        let published = self.repo.git_store().publish(version_of(base)?, None, Some((&mut self.nodes, Some(root))))?;
        match published {
            Some(head) => Ok(Published::Done(Box::new(self.head_of(&head)?))),
            None => {
                self.nodes.discard_pending();
                Ok(Published::Moved)
            }
        }
    }

    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>> {
        unbuilt()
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

/// The store version a head was read at.
fn version_of(head: &Head) -> Result<u64> {
    let version =
        head.op.as_bytes().first_chunk::<8>().ok_or_else(|| Error::Bug(format!("{:?} is no head", head.op)))?;
    Ok(u64::from_be_bytes(*version))
}

#[cfg(test)]
mod tests;
