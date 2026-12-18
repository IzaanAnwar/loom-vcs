//! Trees held as tries in a node store: a tree is the root of a map from path to bytes.

use crate::lanes::history::{FileBytes, Trees};
use crate::lanes::ids::TreeId;
use crate::lanes::trie::{self, MemoryNodes, NodeId, Root};
use crate::{Error, Result};

/// The empty tree's id. Every other tree is named by its root node.
const EMPTY: [u8; 1] = [0];

pub(super) fn root_of(tree: &TreeId) -> Result<Root> {
    match tree.as_bytes() {
        bytes if bytes == EMPTY => Ok(None),
        bytes => {
            let id: [u8; 32] =
                bytes.try_into().map_err(|_| Error::Refused(format!("{tree:?} is not a memory tree")))?;
            Ok(Some(NodeId(id)))
        }
    }
}

pub(super) fn tree_of(root: Root) -> TreeId {
    match root {
        None => TreeId::new(&EMPTY),
        Some(id) => TreeId::new(&id.0),
    }
    .expect("a tree id is 1 or 32 bytes")
}

/// Builds a tree from paths and bytes in one pass, for a large base tree.
pub fn tree_from(nodes: &mut MemoryNodes, files: Vec<(String, FileBytes)>) -> Result<TreeId> {
    let entries = files.into_iter().map(|(path, bytes)| (path.into_bytes().into_boxed_slice(), bytes)).collect();
    Ok(tree_of(trie::from_entries(nodes, entries)?))
}

impl Trees for MemoryNodes {
    fn empty_tree(&mut self) -> Result<TreeId> {
        Ok(tree_of(None))
    }

    fn file(&self, tree: &TreeId, path: &str) -> Result<Option<FileBytes>> {
        trie::get(self, root_of(tree)?, path.as_bytes())
    }

    fn edit(&mut self, base: &TreeId, edits: &[(String, Option<FileBytes>)]) -> Result<TreeId> {
        let mut root = root_of(base)?;
        for (path, bytes) in edits {
            root = match bytes {
                Some(bytes) => Some(trie::insert(self, root, path.as_bytes(), bytes)?),
                None => trie::remove(self, root, path.as_bytes())?,
            };
        }
        Ok(tree_of(root))
    }
}
