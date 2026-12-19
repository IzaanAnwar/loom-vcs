//! The records a store's head names besides its history: one trie whose entries are the roots of the rest, so a write
//! that changes one record rewrites a path of nodes and the head stays one root.

use std::collections::HashSet;

use super::lane_store::{LaneRoot, Nesting};
use super::trie::{self, NodeId, NodeStore, Root};
use crate::{Error, Result};

const LANES: &[u8] = b"lanes";

/// What the records hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Records {
    pub lanes: LaneRoot,
}

impl Records {
    /// The records at `root`; no root is the empty records of a new store.
    pub fn read(nodes: &dyn NodeStore, root: Root) -> Result<Self> {
        let lanes = trie::get(nodes, root, LANES)?.map(|bytes| LaneRoot::decode(&bytes)).transpose()?;
        Ok(Self { lanes: lanes.unwrap_or_default() })
    }

    /// Writes the records' top node; what it names is written already.
    pub fn write(&self, nodes: &mut dyn NodeStore) -> Result<NodeId> {
        trie::from_entries(nodes, vec![(LANES.into(), self.lanes.encode()?.into())])?
            .ok_or_else(|| Error::Refused("the records are never empty".into()))
    }
}

/// Enters every node the records at `root` reach, through every trie they keep, as `trie::walk` does for one.
pub fn walk(
    nodes: &dyn NodeStore,
    root: Root,
    seen: &mut HashSet<NodeId>,
    stop: &dyn Fn(&NodeId) -> bool,
    visit: &mut dyn FnMut(&NodeId) -> Result<()>,
) -> Result<()> {
    let mut lane_roots = vec![];
    trie::walk(nodes, root, seen, stop, &mut |id, entries| {
        for (_, value) in entries.iter().filter(|(key, _)| key.as_ref() == LANES) {
            lane_roots.push(LaneRoot::decode(value)?);
        }
        visit(id)
    })?;
    let mut inner = vec![];
    for lanes in lane_roots {
        for (root, nesting) in lanes.tries() {
            trie::walk(nodes, root, seen, stop, &mut |id, entries| {
                if nesting == Nesting::Nested {
                    for (_, value) in entries {
                        let id: [u8; 32] = value.as_ref().try_into().map_err(|_| {
                            Error::Refused(format!("a nested lane trie root in node {id:?} is corrupt"))
                        })?;
                        inner.push(NodeId(id));
                    }
                }
                visit(id)
            })?;
        }
    }
    for root in inner {
        trie::walk(nodes, Some(root), seen, stop, &mut |id, _| visit(id))?;
    }
    Ok(())
}
