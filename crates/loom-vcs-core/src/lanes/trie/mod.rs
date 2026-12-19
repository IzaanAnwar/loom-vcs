//! A persistent map from bytes to bytes: a hash trie of fanout 16 over content-addressed nodes.
//!
//! A change rewrites only the nodes on its key's path, about log16(entries) of them, so the bytes a change writes grow
//! with neither the size of the map nor anything else stored beside it. Old roots stay readable: an operation that
//! names a root names a whole map, which is how undo restores lanes.
//!
//! Keys are placed by the nibbles of their BLAKE2b hash, so the trie stays balanced for any keys, sequential ones
//! included. A subtree of at most `BUCKET` entries is always one leaf, so the shape is a function of the entries.

use std::collections::HashSet;

mod node;
mod nodes;

pub use self::nodes::{MemoryNodes, NodeId, NodeStore};

pub use self::node::Entry;
use self::node::{BUCKET, MAX_DEPTH, Node};
use crate::Result;

/// A map: its root node, or `None` when it is empty.
pub type Root = Option<NodeId>;

/// The value at `key`, if any.
pub fn get(store: &dyn NodeStore, root: Root, key: &[u8]) -> Result<Option<Box<[u8]>>> {
    let hash = NodeId::of(key).0;
    let mut at = root;
    let mut depth = 0;
    while let Some(id) = at {
        match load_at(store, &id, depth)? {
            Node::Leaf(entries) => return Ok(find(&entries, key).ok().map(|i| entries[i].1.clone())),
            Node::Branch { children, .. } => {
                at = children.iter().find(|(n, _)| *n == nibble(&hash, depth)).map(|(_, id)| *id);
                depth += 1;
            }
        }
    }
    Ok(None)
}

/// The map with `key` set to `value`.
pub fn insert(store: &mut dyn NodeStore, root: Root, key: &[u8], value: &[u8]) -> Result<NodeId> {
    let hash = NodeId::of(key).0;
    Ok(insert_at(store, root, (key.into(), value.into()), &hash, 0)?.0)
}

/// The map without `key`.
pub fn remove(store: &mut dyn NodeStore, root: Root, key: &[u8]) -> Result<Root> {
    let hash = NodeId::of(key).0;
    match root {
        None => Ok(None),
        Some(id) => Ok(remove_at(store, id, key, &hash, 0)?.0),
    }
}

/// Every entry, in no particular order. Meant for small maps, such as one copy's retired generations.
pub fn entries(store: &dyn NodeStore, root: Root) -> Result<Vec<Entry>> {
    let mut out = vec![];
    if let Some(id) = root {
        collect(store, &id, &mut out)?;
    }
    Ok(out)
}

/// The map holding `entries`, built in one pass: no node is written that the result does not use. A key given twice
/// is refused.
pub fn from_entries(store: &mut dyn NodeStore, mut entries: Vec<Entry>) -> Result<Root> {
    entries.sort();
    if let Some(pair) = entries.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(crate::Error::Refused(format!("key {:?} given twice", pair[0].0)));
    }
    if entries.is_empty() { Ok(None) } else { Ok(Some(build(store, entries, 0)?)) }
}

/// A key whose value differs between two maps: the value in the first, and in the second.
pub type Change = (Box<[u8]>, Option<Box<[u8]>>, Option<Box<[u8]>>);

/// Every key whose value differs between `a` and `b`. Equal maps share equal subtrees, which are skipped without being
/// read, so the cost follows the differences, not the size of the maps.
pub fn diff(store: &dyn NodeStore, a: Root, b: Root) -> Result<Vec<Change>> {
    let mut out = vec![];
    diff_at(store, a, b, 0, &mut out)?;
    Ok(out)
}

fn diff_at(store: &dyn NodeStore, a: Root, b: Root, depth: usize, out: &mut Vec<Change>) -> Result<()> {
    if a == b {
        return Ok(());
    }
    let (na, nb) =
        (a.map(|id| load_at(store, &id, depth)).transpose()?, b.map(|id| load_at(store, &id, depth)).transpose()?);
    if let (Some(Node::Branch { children: ca, .. }), Some(Node::Branch { children: cb, .. })) = (&na, &nb) {
        let child = |children: &[(u8, NodeId)], n: u8| children.iter().find(|(c, _)| *c == n).map(|(_, id)| *id);
        for n in 0..16u8 {
            diff_at(store, child(ca, n), child(cb, n), depth + 1, out)?;
        }
        return Ok(());
    }
    let (mut ea, mut eb) = (vec![], vec![]);
    for (node, entries) in [(na, &mut ea), (nb, &mut eb)] {
        if let Some(node) = node {
            collect_node(store, node, entries)?;
        }
    }
    ea.sort();
    eb.sort();
    merge_changes(ea, eb, out);
    Ok(())
}

/// The changes between two key-sorted entry lists.
fn merge_changes(a: Vec<Entry>, b: Vec<Entry>, out: &mut Vec<Change>) {
    let (mut a, mut b) = (a.into_iter().peekable(), b.into_iter().peekable());
    loop {
        let order = match (a.peek(), b.peek()) {
            (None, None) => return,
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => x.0.cmp(&y.0),
        };
        match order {
            std::cmp::Ordering::Less => {
                let (k, v) = a.next().expect("peeked");
                out.push((k, Some(v), None));
            }
            std::cmp::Ordering::Greater => {
                let (k, v) = b.next().expect("peeked");
                out.push((k, None, Some(v)));
            }
            std::cmp::Ordering::Equal => {
                let ((k, va), (_, vb)) = (a.next().expect("peeked"), b.next().expect("peeked"));
                if va != vb {
                    out.push((k, Some(va), Some(vb)));
                }
            }
        }
    }
}

/// The number of entries.
pub fn len(store: &dyn NodeStore, root: Root) -> Result<u64> {
    Ok(match root {
        None => 0,
        Some(id) => match load(store, &id)? {
            Node::Leaf(entries) => entries.len() as u64,
            Node::Branch { count, .. } => count,
        },
    })
}

/// Enters every node `root` reaches that is not in `seen` and that `stop` does not name, adding it to `seen` and
/// passing it to `visit` with its entries when it is a leaf. A node not entered is not looked below: a caller whose
/// `seen` or `stop` holds only whole subtrees visits exactly the nodes outside them.
pub fn walk(
    store: &dyn NodeStore,
    root: Root,
    seen: &mut HashSet<NodeId>,
    stop: &dyn Fn(&NodeId) -> bool,
    visit: &mut dyn FnMut(&NodeId, &[Entry]) -> Result<()>,
) -> Result<()> {
    let mut queue: Vec<NodeId> = root.into_iter().collect();
    while let Some(id) = queue.pop() {
        if seen.contains(&id) || stop(&id) {
            continue;
        }
        seen.insert(id);
        match load(store, &id)? {
            Node::Leaf(entries) => visit(&id, &entries)?,
            Node::Branch { children, .. } => {
                visit(&id, &[])?;
                queue.extend(children.into_iter().map(|(_, child)| child));
            }
        }
    }
    Ok(())
}

fn insert_at(
    store: &mut dyn NodeStore,
    at: Root,
    entry: Entry,
    hash: &[u8; 32],
    depth: usize,
) -> Result<(NodeId, bool)> {
    let Some(id) = at else { return Ok((store.put(Node::Leaf(vec![entry]).encode()?)?, true)) };
    match load_at(store, &id, depth)? {
        Node::Leaf(mut entries) => {
            let added = match find(&entries, &entry.0) {
                Ok(i) => {
                    entries[i] = entry;
                    false
                }
                Err(i) => {
                    entries.insert(i, entry);
                    true
                }
            };
            Ok((build(store, entries, depth)?, added))
        }
        Node::Branch { count, mut children } => {
            let n = nibble(hash, depth);
            let slot = children.iter().position(|(c, _)| *c == n);
            let (child, added) = insert_at(store, slot.map(|i| children[i].1), entry, hash, depth + 1)?;
            match slot {
                Some(i) => children[i].1 = child,
                None => children.insert(children.partition_point(|(c, _)| *c < n), (n, child)),
            }
            let count = count + u64::from(added);
            Ok((store.put(Node::Branch { count, children }.encode()?)?, added))
        }
    }
}

fn remove_at(store: &mut dyn NodeStore, id: NodeId, key: &[u8], hash: &[u8; 32], depth: usize) -> Result<(Root, bool)> {
    match load_at(store, &id, depth)? {
        Node::Leaf(mut entries) => match find(&entries, key) {
            Err(_) => Ok((Some(id), false)),
            Ok(i) => {
                entries.remove(i);
                Ok((if entries.is_empty() { None } else { Some(store.put(Node::Leaf(entries).encode()?)?) }, true))
            }
        },
        Node::Branch { count, mut children } => {
            let n = nibble(hash, depth);
            let Some(i) = children.iter().position(|(c, _)| *c == n) else { return Ok((Some(id), false)) };
            let (child, removed) = remove_at(store, children[i].1, key, hash, depth + 1)?;
            if !removed {
                return Ok((Some(id), false));
            }
            match child {
                Some(child) => children[i].1 = child,
                None => {
                    children.remove(i);
                }
            }
            let branch = Node::Branch { count: count - 1, children };
            if count - 1 > BUCKET as u64 {
                return Ok((Some(store.put(branch.encode()?)?), true));
            }
            let mut rest = vec![];
            collect_node(store, branch, &mut rest)?;
            rest.sort();
            Ok((Some(store.put(Node::Leaf(rest).encode()?)?), true))
        }
    }
}

/// The canonical subtree for `entries` (sorted by key) at `depth`.
fn build(store: &mut dyn NodeStore, entries: Vec<Entry>, depth: usize) -> Result<NodeId> {
    if entries.len() <= BUCKET || depth == MAX_DEPTH {
        return store.put(Node::Leaf(entries).encode()?);
    }
    let count = entries.len() as u64;
    let mut groups: [Vec<Entry>; 16] = Default::default();
    for entry in entries {
        groups[nibble(&NodeId::of(&entry.0).0, depth) as usize].push(entry);
    }
    let mut children = vec![];
    for (n, group) in groups.into_iter().enumerate().filter(|(_, g)| !g.is_empty()) {
        children.push((n as u8, build(store, group, depth + 1)?));
    }
    store.put(Node::Branch { count, children }.encode()?)
}

fn collect(store: &dyn NodeStore, id: &NodeId, out: &mut Vec<Entry>) -> Result<()> {
    collect_node(store, load(store, id)?, out)
}

fn collect_node(store: &dyn NodeStore, node: Node, out: &mut Vec<Entry>) -> Result<()> {
    match node {
        Node::Leaf(entries) => out.extend(entries),
        Node::Branch { children, .. } => {
            for (_, child) in children {
                collect(store, &child, out)?;
            }
        }
    }
    Ok(())
}

fn load(store: &dyn NodeStore, id: &NodeId) -> Result<Node> {
    Node::decode(&store.get(id)?)
}

/// Loads a node met at `depth`, where a branch below the last nibble would be corrupt.
fn load_at(store: &dyn NodeStore, id: &NodeId, depth: usize) -> Result<Node> {
    match load(store, id)? {
        Node::Branch { .. } if depth >= MAX_DEPTH => {
            Err(crate::Error::Refused(format!("lane store node {id:?} is a branch below the last nibble")))
        }
        node => Ok(node),
    }
}

fn find(entries: &[Entry], key: &[u8]) -> std::result::Result<usize, usize> {
    entries.binary_search_by(|(k, _)| k.as_ref().cmp(key))
}

fn nibble(hash: &[u8; 32], depth: usize) -> u8 {
    let byte = hash[depth / 2];
    if depth.is_multiple_of(2) { byte >> 4 } else { byte & 0x0f }
}

#[cfg(test)]
mod tests;
