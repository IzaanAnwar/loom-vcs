//! Where trie nodes live: content-addressed, written once, never changed.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use blake2::digest::consts::U32;
use blake2::{Blake2b, Digest as _};

use crate::lanes::ids::hex;
use crate::{Error, Result};

/// A node's name: the BLAKE2b-256 hash of its bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub [u8; 32]);

impl NodeId {
    pub fn of(bytes: &[u8]) -> Self {
        Self(Blake2b::<U32>::digest(bytes).into())
    }
}

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeId({})", &hex(&self.0)[..12])
    }
}

/// A content-addressed store of immutable nodes.
pub trait NodeStore {
    /// Reads a node. A node that is named but missing is an error, never an empty node.
    fn get(&self, id: &NodeId) -> Result<Arc<[u8]>>;
    /// Stores a node and returns its name. Storing the same bytes twice is one node.
    fn put(&mut self, bytes: Vec<u8>) -> Result<NodeId>;
}

/// Nodes held in memory, counting what each write added, so tests can measure the bytes a change costs.
#[derive(Clone, Default)]
pub struct MemoryNodes {
    nodes: HashMap<NodeId, Arc<[u8]>>,
    bytes_written: u64,
}

impl MemoryNodes {
    /// Bytes of new nodes stored so far. A node stored again costs nothing.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

impl NodeStore for MemoryNodes {
    fn get(&self, id: &NodeId) -> Result<Arc<[u8]>> {
        self.nodes.get(id).cloned().ok_or_else(|| Error::NotFound(format!("{id:?}")))
    }

    fn put(&mut self, bytes: Vec<u8>) -> Result<NodeId> {
        let id = NodeId::of(&bytes);
        let len = bytes.len() as u64;
        if let std::collections::hash_map::Entry::Vacant(slot) = self.nodes.entry(id) {
            slot.insert(bytes.into());
            self.bytes_written += len;
        }
        Ok(id)
    }
}
