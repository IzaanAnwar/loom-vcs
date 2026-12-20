//! The records' nodes on disk, `<store>/records/nodes/<2 hex>/<62 hex>`, each named by the BLAKE2b hash of its bytes
//! and checked against it on every read.
//!
//! A write's new nodes stay in memory until it publishes; the publisher places those its records reach under one
//! protocol: each is written to a private file and flushed, one `order` puts all of them ahead of what comes next,
//! then each is renamed into its shard, and every shard it is named in or found in is flushed, with `nodes/` itself,
//! on every write, since a writer cut before its flush leaves names only in memory. A node found under its name
//! already is read back and its hash checked first: a power cut can keep a name and lose its content, and one
//! that fails is replaced. So a name in `nodes/` always means whole content, and `HEAD` is renamed in only after.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::durable;
use crate::error::{Error, Result};
use crate::fault::kill_point;
use crate::lanes::ids::hex;
use crate::lanes::records;
use crate::lanes::trie::{NodeId, NodeStore, Root};

pub(crate) const RECORDS_DIR: &str = "records";

#[derive(Debug)]
pub(crate) struct DiskNodes {
    /// `<store>/records`.
    dir: PathBuf,
    /// Nodes written since the last publish, not yet on disk.
    pending: HashMap<NodeId, Arc<[u8]>>,
}

impl DiskNodes {
    pub(crate) fn new(root: &Path) -> Self {
        Self { dir: root.join(RECORDS_DIR), pending: HashMap::new() }
    }

    /// Makes the directories nodes go under, with the store, so their names are as durable as the store's: a write
    /// flushes only the shards it puts nodes in, and the directory that lists them.
    pub(crate) fn init(root: &Path) -> Result<()> {
        let dir = root.join(RECORDS_DIR);
        for sub in ["nodes", "incoming"] {
            std::fs::create_dir_all(dir.join(sub)).map_err(Error::io(dir.display()))?;
        }
        Ok(())
    }

    fn path(&self, id: &NodeId) -> PathBuf {
        let name = hex(&id.0);
        self.dir.join("nodes").join(&name[..2]).join(&name[2..])
    }

    /// Every node named on disk.
    pub(crate) fn named(&self) -> Result<Vec<NodeId>> {
        let nodes = self.dir.join("nodes");
        let mut out = vec![];
        let Ok(shards) = std::fs::read_dir(&nodes) else { return Ok(out) };
        for shard in shards {
            let shard = shard.map_err(Error::io(nodes.display()))?;
            let prefix = shard.file_name().to_string_lossy().into_owned();
            for node in std::fs::read_dir(shard.path()).map_err(Error::io(shard.path().display()))? {
                let name = node.map_err(Error::io(shard.path().display()))?.file_name();
                if let Some(id) = node_id(&format!("{prefix}{}", name.to_string_lossy())) {
                    out.push(id);
                }
            }
        }
        Ok(out)
    }

    /// Removes a node nothing names. A removal a power cut undoes leaves the same garbage for the next sweep, so it is
    /// not flushed.
    pub(crate) fn remove(&self, id: &NodeId) -> Result<()> {
        match std::fs::remove_file(self.path(id)) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io(self.path(id).display())(e)),
            _ => Ok(()),
        }
    }

    /// Removes the private files of placements that never finished. Only under the store lock: no placement runs then.
    pub(crate) fn clear_incoming(&self) -> Result<()> {
        let incoming = self.dir.join("incoming");
        let Ok(entries) = std::fs::read_dir(&incoming) else { return Ok(()) };
        for entry in entries.flatten() {
            std::fs::remove_file(entry.path()).map_err(Error::io(entry.path().display()))?;
        }
        Ok(())
    }

    /// Forgets the nodes of a write that will not publish.
    pub(crate) fn discard_pending(&mut self) {
        self.pending.clear();
    }

    /// Whether the node on disk under `id`'s name holds what the name says.
    fn intact(&self, id: &NodeId) -> Result<bool> {
        match std::fs::read(self.path(id)) {
            Ok(bytes) => Ok(NodeId::of(&bytes) == *id),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Error::io(self.path(id).display())(e)),
        }
    }

    /// Puts on disk every pending node the records at `root` reach, by the protocol at the top of this module, and
    /// returns how many it named. Issues no barrier: the head that names them does.
    pub(crate) fn place(&mut self, root: Root) -> Result<u64> {
        let mut reached = vec![];
        let pending = &self.pending;
        records::walk(self, root, &mut HashSet::new(), &|id| !pending.contains_key(id), &mut |id| {
            reached.push(*id);
            Ok(())
        })?;
        let incoming = self.dir.join("incoming");
        let mut shards = BTreeSet::new();
        let mut written = vec![];
        for id in &reached {
            let to = self.path(id);
            shards.insert(to.parent().expect("a shard").to_path_buf());
            if self.intact(id)? {
                continue;
            }
            std::fs::create_dir_all(&incoming).map_err(Error::io(incoming.display()))?;
            let tmp = incoming.join(format!("{}.{}", hex(&id.0), std::process::id()));
            std::fs::write(&tmp, &self.pending[id]).map_err(Error::io(tmp.display()))?;
            durable::sync_file(&tmp)?;
            written.push((tmp, to));
        }
        if !written.is_empty() {
            durable::order(&self.dir)?;
            kill_point("nodes.ordered");
            for (tmp, to) in &written {
                let shard = to.parent().expect("a shard");
                std::fs::create_dir_all(shard).map_err(Error::io(shard.display()))?;
                std::fs::rename(tmp, to).map_err(Error::io(to.display()))?;
            }
            kill_point("nodes.renamed");
        }
        // Flushed even when every node was found under its name: a writer cut before its flush may have left a node,
        // or the shard holding it, named only in memory.
        shards.iter().try_for_each(|shard| durable::sync_dir(shard))?;
        durable::sync_dir(&self.dir.join("nodes"))?;
        self.discard_pending();
        Ok(written.len() as u64)
    }
}

/// The node a file is named for, if its name is one.
fn node_id(hex: &str) -> Option<NodeId> {
    if hex.len() != 64 {
        return None;
    }
    let mut id = [0u8; 32];
    for (at, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * at..2 * at + 2)?, 16).ok()?;
    }
    Some(NodeId(id))
}

impl NodeStore for DiskNodes {
    fn get(&self, id: &NodeId) -> Result<Arc<[u8]>> {
        if let Some(bytes) = self.pending.get(id) {
            return Ok(bytes.clone());
        }
        let path = self.path(id);
        let bytes = std::fs::read(&path).map_err(|e| match e.kind() {
            ErrorKind::NotFound => Error::Stale(format!("record node {} is gone", hex(&id.0))),
            _ => Error::io(path.display())(e),
        })?;
        if NodeId::of(&bytes) != *id {
            return Err(Error::Engine {
                context: "reading the records".into(),
                message: format!("{} fails its hash check", path.display()),
            });
        }
        Ok(bytes.into())
    }

    fn put(&mut self, bytes: Vec<u8>) -> Result<NodeId> {
        let id = NodeId::of(&bytes);
        self.pending.entry(id).or_insert_with(|| bytes.into());
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lanes::lane_store::LaneRoot;
    use crate::lanes::records::Records;

    fn records(nodes: &mut DiskNodes, next: u64) -> NodeId {
        let mut lanes = LaneRoot::default();
        for _ in 0..next {
            lanes.allocate();
        }
        Records { lanes, ..Records::default() }.write(nodes).unwrap()
    }

    fn named(dir: &Path) -> usize {
        walk_files(&dir.join(RECORDS_DIR).join("nodes"))
    }

    fn walk_files(dir: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
        entries.flatten().map(|e| if e.path().is_dir() { walk_files(&e.path()) } else { 1 }).sum()
    }

    #[test]
    fn only_nodes_the_records_reach_are_placed_and_they_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut nodes = DiskNodes::new(dir.path());
        records(&mut nodes, 1);
        let root = records(&mut nodes, 2);
        assert_eq!(nodes.place(Some(root)).unwrap(), 1, "the first records were replaced before the publish");
        assert_eq!(named(dir.path()), 1);
        assert_eq!(Records::read(&DiskNodes::new(dir.path()), Some(root)).unwrap().lanes.allocate(), 3);
        assert_eq!(nodes.place(Some(root)).unwrap(), 0, "placed already");
    }

    /// A power cut can keep a node's name and lose its content: that node is replaced, never trusted.
    #[test]
    fn a_named_node_that_fails_its_hash_check_is_replaced_when_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut nodes = DiskNodes::new(dir.path());
        let root = records(&mut nodes, 1);
        nodes.place(Some(root)).unwrap();
        let path = nodes.path(&root);
        std::fs::write(&path, b"").unwrap();
        let err = Records::read(&DiskNodes::new(dir.path()), Some(root)).unwrap_err();
        assert!(err.to_string().contains("hash check"), "{err}");
        assert_eq!(records(&mut nodes, 1), root);
        assert_eq!(nodes.place(Some(root)).unwrap(), 1);
        Records::read(&DiskNodes::new(dir.path()), Some(root)).unwrap();
    }
}
