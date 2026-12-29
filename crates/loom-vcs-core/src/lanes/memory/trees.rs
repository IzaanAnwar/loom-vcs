//! Trees held as tries in a node store: a tree is the root of a map from path to the file's kind and the id of its
//! bytes.
//!
//! A file's bytes are a node of their own, named by their hash, so a file of any size fits behind a trie value of 33
//! bytes, and equal files are stored once.

use std::sync::Arc;

use crate::lanes::history::{File, FileBytes, FileKind, Trees};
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

/// The file a tree's value names.
pub(super) fn file_of(nodes: &dyn NodeStore, value: &[u8]) -> Result<File> {
    let (kind, id) = kind_of(value)?;
    let bytes: FileBytes = nodes.get(&node_id(id, corrupt)?)?.as_ref().into();
    Ok(File { kind, bytes })
}

/// A tree value's kind, and the id of its bytes.
fn kind_of(value: &[u8]) -> Result<(FileKind, &[u8])> {
    let (kind, id) = value.split_first().ok_or_else(|| Error::Refused(corrupt()))?;
    let kind = match kind {
        b'n' => FileKind::Normal,
        b'x' => FileKind::Executable,
        b'l' => FileKind::Symlink,
        b'g' => FileKind::Gitlink,
        _ => return Err(Error::Refused(corrupt())),
    };
    Ok((kind, id))
}

fn corrupt() -> String {
    "a tree names a file by a corrupt value".to_owned()
}

/// Stores a file's bytes and returns the value a tree holds for it.
fn value_of(nodes: &mut dyn NodeStore, file: &File) -> Result<Box<[u8]>> {
    let blob = nodes.put(file.bytes.to_vec())?;
    let kind = match file.kind {
        FileKind::Normal => b'n',
        FileKind::Executable => b'x',
        FileKind::Symlink => b'l',
        FileKind::Gitlink => b'g',
    };
    Ok([&[kind][..], &blob.0].concat().into_boxed_slice())
}

/// Builds a tree from paths and files in one pass, for a large base tree.
pub fn tree_from(nodes: &mut dyn NodeStore, files: Vec<(String, File)>) -> Result<TreeId> {
    let mut entries = Vec::with_capacity(files.len());
    for (path, file) in files {
        entries.push((path.into_bytes().into_boxed_slice(), value_of(nodes, &file)?));
    }
    Ok(tree_of(trie::from_entries(nodes, entries)?))
}

/// A path whose file differs between two trees, with what each holds there.
pub(super) type Change = (String, Option<File>, Option<File>);

/// Every path whose file differs between `from` and `to`.
pub(super) fn changes(nodes: &dyn NodeStore, from: &TreeId, to: &TreeId) -> Result<Vec<Change>> {
    let read = |value: Option<Box<[u8]>>| value.map(|v| file_of(nodes, &v)).transpose();
    let mut out = vec![];
    for (path, before, after) in trie::diff(nodes, root_of(from)?, root_of(to)?)? {
        let path = String::from_utf8(path.into_vec()).map_err(|_| Error::Refused("a path is not UTF-8".into()))?;
        out.push((path, read(before)?, read(after)?));
    }
    Ok(out)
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

    fn file(&self, tree: &TreeId, path: &str) -> Result<Option<File>> {
        trie::get(self, root_of(tree)?, path.as_bytes())?.map(|value| file_of(self, &value)).transpose()
    }

    fn edit(&mut self, base: &TreeId, edits: &[(String, Option<File>)]) -> Result<TreeId> {
        self.edits += 1;
        let mut root = root_of(base)?;
        for (path, file) in edits {
            root = match file {
                Some(file) => {
                    let value = value_of(self, file)?;
                    Some(trie::insert(self, root, path.as_bytes(), &value)?)
                }
                None => trie::remove(self, root, path.as_bytes())?,
            };
        }
        Ok(tree_of(root))
    }

    fn diff(&self, from: &TreeId, to: &TreeId) -> Result<Vec<(String, Option<File>)>> {
        let mut diff: Vec<_> = changes(self, from, to)?.into_iter().map(|(path, _, after)| (path, after)).collect();
        diff.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(diff)
    }

    fn markers_left(&self, _base: &TreeId, _edited: &TreeId) -> Result<Vec<String>> {
        // Memory trees hold no conflicts: their merge keeps both versions as text.
        Ok(vec![])
    }

    fn paths(&self, tree: &TreeId) -> Result<Vec<(String, FileKind)>> {
        let mut paths = vec![];
        for (path, value) in trie::entries(self, root_of(tree)?)? {
            let path = String::from_utf8(path.into_vec()).map_err(|_| Error::Refused("a path is not UTF-8".into()))?;
            paths.push((path, kind_of(&value)?.0));
        }
        paths.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(paths)
    }
}

fn node_id(bytes: &[u8], why: impl FnOnce() -> String) -> Result<NodeId> {
    let id: [u8; 32] = bytes.try_into().map_err(|_| Error::Refused(why()))?;
    Ok(NodeId(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_keeps_each_file_kind_and_a_diff_names_only_what_differs() {
        let mut trees = MemoryTrees::default();
        let empty = trees.empty_tree().unwrap();
        let tool = File { kind: FileKind::Executable, bytes: b"#!/bin/sh\n"[..].into() };
        let link = File { kind: FileKind::Symlink, bytes: b"tool"[..].into() };
        let files = [("tool", tool.clone()), ("link", link.clone()), ("a.txt", File::normal(&b"a"[..]))];
        let edits: Vec<_> = files.iter().map(|(p, f)| (p.to_string(), Some(f.clone()))).collect();
        let first = trees.edit(&empty, &edits).unwrap();
        assert_eq!(trees.file(&first, "tool").unwrap(), Some(tool.clone()));
        assert_eq!(trees.file(&first, "link").unwrap(), Some(link));

        let normal = File::normal(tool.bytes.clone());
        let second = trees.edit(&first, &[("tool".into(), Some(normal.clone())), ("a.txt".into(), None)]).unwrap();
        let diff = trees.diff(&first, &second).unwrap();
        assert_eq!(diff, vec![("a.txt".to_string(), None), ("tool".to_string(), Some(normal))]);
        assert_eq!(trees.diff(&second, &second).unwrap(), vec![]);
        assert_eq!(trees.diff(&empty, &first).unwrap().len(), 3);
        let kinds = [("a.txt", FileKind::Normal), ("link", FileKind::Symlink), ("tool", FileKind::Executable)];
        assert_eq!(trees.paths(&first).unwrap(), kinds.map(|(p, k)| (p.to_string(), k)));
    }
}
