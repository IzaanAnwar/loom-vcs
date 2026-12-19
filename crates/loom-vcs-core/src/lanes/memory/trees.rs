//! Trees held as tries in a node store: a tree is the root of a map from path to the id of the file's bytes.
//!
//! A file's bytes are a node of their own, named by their hash, so a file of any size fits behind a trie value of 32
//! bytes, and equal files are stored once.

use std::sync::Arc;

use crate::lanes::history::{FileBytes, Trees};
use crate::lanes::ids::TreeId;
use crate::lanes::trie::{self, MemoryNodes, NodeId, NodeStore, Root};
use crate::{Error, Result};

/// The empty tree's id. Every other tree is named by its root node.
const EMPTY: [u8; 1] = [0];

pub(super) fn root_of(tree: &TreeId) -> Result<Root> {
    match tree.as_bytes() {
        bytes if bytes == EMPTY => Ok(None),
        bytes => Ok(Some(node_id(bytes, || format!("{tree:?} is not a memory tree"))?)),
    }
}

pub(super) fn tree_of(root: Root) -> TreeId {
    match root {
        None => TreeId::new(&EMPTY),
        Some(id) => TreeId::new(&id.0),
    }
    .expect("a tree id is 1 or 32 bytes")
}

/// The bytes a tree's value names.
pub(super) fn blob(nodes: &dyn NodeStore, id: &[u8]) -> Result<FileBytes> {
    let id = node_id(id, || "a tree names a file by a corrupt id".to_owned())?;
    Ok(nodes.get(&id)?.as_ref().into())
}

/// Builds a tree from paths and bytes in one pass, for a large base tree.
pub fn tree_from(nodes: &mut dyn NodeStore, files: Vec<(String, FileBytes)>) -> Result<TreeId> {
    let mut entries = Vec::with_capacity(files.len());
    for (path, bytes) in files {
        let blob = nodes.put(bytes.into_vec())?;
        entries.push((path.into_bytes().into_boxed_slice(), blob.0.as_slice().into()));
    }
    Ok(tree_of(trie::from_entries(nodes, entries)?))
}

/// What a memory history's store has done so far. The difference of two readings is what the work between them cost.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Costs {
    /// Nodes read, files' bytes included.
    pub node_reads: u64,
    /// Nodes written, counting one that was already stored.
    pub node_writes: u64,
    /// Bytes of the nodes that were new to the store.
    pub new_bytes: u64,
    /// Trees built from another by edits: one for each capture, and one for each change a publish merges into.
    pub tree_edits: u64,
}

impl Costs {
    pub fn since(self, earlier: Costs) -> Costs {
        Costs {
            node_reads: self.node_reads - earlier.node_reads,
            node_writes: self.node_writes - earlier.node_writes,
            new_bytes: self.new_bytes - earlier.new_bytes,
            tree_edits: self.tree_edits - earlier.tree_edits,
        }
    }
}

/// Trees over memory nodes, counting the trees built.
#[derive(Default)]
pub(super) struct MemoryTrees {
    nodes: MemoryNodes,
    edits: u64,
}

impl MemoryTrees {
    pub(super) fn costs(&self) -> Costs {
        Costs {
            node_reads: self.nodes.reads(),
            node_writes: self.nodes.writes(),
            new_bytes: self.nodes.bytes_written(),
            tree_edits: self.edits,
        }
    }
}

impl NodeStore for MemoryTrees {
    fn get(&self, id: &NodeId) -> Result<Arc<[u8]>> {
        self.nodes.get(id)
    }

    fn put(&mut self, bytes: Vec<u8>) -> Result<NodeId> {
        self.nodes.put(bytes)
    }
}

impl Trees for MemoryTrees {
    fn empty_tree(&mut self) -> Result<TreeId> {
        Ok(tree_of(None))
    }

    fn file(&self, tree: &TreeId, path: &str) -> Result<Option<FileBytes>> {
        trie::get(self, root_of(tree)?, path.as_bytes())?.map(|id| blob(self, &id)).transpose()
    }

    fn edit(&mut self, base: &TreeId, edits: &[(String, Option<FileBytes>)]) -> Result<TreeId> {
        self.edits += 1;
        let mut root = root_of(base)?;
        for (path, bytes) in edits {
            root = match bytes {
                Some(bytes) => {
                    let blob = self.put(bytes.to_vec())?;
                    Some(trie::insert(self, root, path.as_bytes(), &blob.0)?)
                }
                None => trie::remove(self, root, path.as_bytes())?,
            };
        }
        Ok(tree_of(root))
    }
}

fn node_id(bytes: &[u8], why: impl FnOnce() -> String) -> Result<NodeId> {
    let id: [u8; 32] = bytes.try_into().map_err(|_| Error::Refused(why()))?;
    Ok(NodeId(id))
}
