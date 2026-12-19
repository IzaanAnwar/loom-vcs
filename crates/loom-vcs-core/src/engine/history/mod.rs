//! The lanes engine's history over a store: lanes and changes as the store's one commit point names them.

mod markers;
mod trees;

use self::trees::JjTrees;
use super::model::Repo;
use crate::lanes::history::{ChangeTree, Edit, Head, History, Published, PublisherLock, Trees};
use crate::lanes::ids::ChangeId;
use crate::lanes::trie::{NodeId, NodeStore};
use crate::{Error, Result};

/// The lanes of a store and the changes they follow, published through the store's publisher.
pub struct JjHistory {
    repo: Repo,
    trees: JjTrees,
    unbuilt: Unbuilt,
}

impl JjHistory {
    pub fn new(repo: Repo) -> Self {
        let trees = JjTrees::new(repo.jj_store().clone());
        Self { repo, trees, unbuilt: Unbuilt }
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
        unbuilt()
    }

    fn change_tree(&self, _at: &Head, _change: &ChangeId) -> Result<ChangeTree> {
        unbuilt()
    }

    fn publish(&mut self, _base: &Head, _edit: Edit) -> Result<Published> {
        unbuilt()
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
        &self.unbuilt
    }

    fn nodes_mut(&mut self) -> &mut dyn NodeStore {
        &mut self.unbuilt
    }
}

/// Records a store does not hold yet.
struct Unbuilt;

impl NodeStore for Unbuilt {
    fn get(&self, _id: &NodeId) -> Result<std::sync::Arc<[u8]>> {
        unbuilt()
    }

    fn put(&mut self, _bytes: Vec<u8>) -> Result<NodeId> {
        unbuilt()
    }
}
