//! The lanes engine's history over a store: lanes and changes as the store's one commit point names them.

use super::model::Repo;
use crate::lanes::history::{ChangeTree, Edit, File, FileKind, Head, History, Published, PublisherLock, Trees};
use crate::lanes::ids::{ChangeId, TreeId};
use crate::lanes::trie::{NodeId, NodeStore};
use crate::{Error, Result};

/// The lanes of a store and the changes they follow, published through the store's publisher.
pub struct JjHistory {
    repo: Repo,
    unbuilt: Unbuilt,
}

impl JjHistory {
    pub fn new(repo: Repo) -> Self {
        Self { repo, unbuilt: Unbuilt }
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
        &self.unbuilt
    }

    fn trees_mut(&mut self) -> &mut dyn Trees {
        &mut self.unbuilt
    }

    fn nodes(&self) -> &dyn NodeStore {
        &self.unbuilt
    }

    fn nodes_mut(&mut self) -> &mut dyn NodeStore {
        &mut self.unbuilt
    }
}

/// Trees and records a store does not hold yet.
struct Unbuilt;

impl Trees for Unbuilt {
    fn empty_tree(&mut self) -> Result<TreeId> {
        unbuilt()
    }

    fn file(&self, _tree: &TreeId, _path: &str) -> Result<Option<File>> {
        unbuilt()
    }

    fn edit(&mut self, _base: &TreeId, _edits: &[(String, Option<File>)]) -> Result<TreeId> {
        unbuilt()
    }

    fn diff(&self, _from: &TreeId, _to: &TreeId) -> Result<Vec<(String, Option<File>)>> {
        unbuilt()
    }

    fn paths(&self, _tree: &TreeId) -> Result<Vec<(String, FileKind)>> {
        unbuilt()
    }
}

impl NodeStore for Unbuilt {
    fn get(&self, _id: &NodeId) -> Result<std::sync::Arc<[u8]>> {
        unbuilt()
    }

    fn put(&mut self, _bytes: Vec<u8>) -> Result<NodeId> {
        unbuilt()
    }
}
