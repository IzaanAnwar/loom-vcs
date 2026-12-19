//! The records a store's head names besides its history: one trie whose entries are the roots of the rest, so a write
//! that changes one record rewrites a path of nodes and the head stays one root.

use std::collections::HashSet;

use super::ids::TreeId;
use super::lane_store::{LaneRoot, Nesting};
use super::trie::{self, NodeId, NodeStore, Root};
use crate::{Error, Result};

const LANES: &[u8] = b"lanes";
const BACKUPS: &[u8] = b"backups";

/// What the records hold.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Records {
    pub lanes: LaneRoot,
    /// Captures no change could take, each kept whole in a commit no view shows: the commit's id to its tree.
    pub backups: Root,
}

impl Records {
    /// The records at `root`; no root is the empty records of a new store.
    pub fn read(nodes: &dyn NodeStore, root: Root) -> Result<Self> {
        let lanes = trie::get(nodes, root, LANES)?.map(|bytes| LaneRoot::decode(&bytes)).transpose()?;
        let backups = trie::get(nodes, root, BACKUPS)?.map(|bytes| node_id(&bytes)).transpose()?;
        Ok(Self { lanes: lanes.unwrap_or_default(), backups })
    }

    /// Writes the records' top node; what it names is written already.
    pub fn write(&self, nodes: &mut dyn NodeStore) -> Result<NodeId> {
        let mut entries = vec![(LANES.into(), self.lanes.encode()?.into())];
        entries.extend(self.backups.map(|root| (BACKUPS.into(), root.0.into())));
        trie::from_entries(nodes, entries)?.ok_or_else(|| Error::Refused("the records are never empty".into()))
    }

    /// Records a backup: the commit that keeps it, and its tree.
    pub fn add_backup(&mut self, nodes: &mut dyn NodeStore, commit: &[u8], tree: &TreeId) -> Result<()> {
        self.backups = Some(trie::insert(nodes, self.backups, commit, tree.as_bytes())?);
        Ok(())
    }

    /// Every backup, as the commit that keeps it and its tree.
    pub fn backups(&self, nodes: &dyn NodeStore) -> Result<Vec<(Box<[u8]>, TreeId)>> {
        let entries = trie::entries(nodes, self.backups)?;
        entries.into_iter().map(|(commit, tree)| Ok((commit, TreeId::new(&tree)?))).collect()
    }
}

fn node_id(bytes: &[u8]) -> Result<NodeId> {
    let id: [u8; 32] = bytes.try_into().map_err(|_| Error::Refused("a records root is corrupt".into()))?;
    Ok(NodeId(id))
}

/// Enters every node the records at `root` reach, through every trie they keep, as `trie::walk` does for one.
pub fn walk(
    nodes: &dyn NodeStore,
    root: Root,
    seen: &mut HashSet<NodeId>,
    stop: &dyn Fn(&NodeId) -> bool,
    visit: &mut dyn FnMut(&NodeId) -> Result<()>,
) -> Result<()> {
    let (mut lane_roots, mut flat) = (vec![], vec![]);
    trie::walk(nodes, root, seen, stop, &mut |id, entries| {
        for (key, value) in entries.iter() {
            match key.as_ref() {
                LANES => lane_roots.push(LaneRoot::decode(value)?),
                BACKUPS => flat.push(node_id(value)?),
                _ => {}
            }
        }
        visit(id)
    })?;
    for root in flat {
        trie::walk(nodes, Some(root), seen, stop, &mut |id, _| visit(id))?;
    }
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
