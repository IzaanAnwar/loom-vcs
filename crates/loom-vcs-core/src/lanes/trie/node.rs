//! A trie node and its bytes.

use super::nodes::NodeId;
use crate::Result;
use crate::lanes::codec::{Reader, Writer};

/// The most entries a leaf holds. A subtree with more is a branch; one with this many or fewer is a leaf, so the
/// shape depends only on the entries, and equal maps have equal roots.
pub const BUCKET: usize = 8;
/// Nibbles in a key's hash. A leaf this deep holds every key with that hash, however many.
pub const MAX_DEPTH: usize = 64;
/// The most entries a decoded leaf may claim; only keys whose 256-bit hashes collide could exceed `BUCKET`.
const MAX_LEAF: usize = 1024;

/// A key and its value.
pub type Entry = (Box<[u8]>, Box<[u8]>);

#[derive(Debug, PartialEq, Eq)]
pub enum Node {
    /// Entries sorted by key.
    Leaf(Vec<Entry>),
    /// Children by the next nibble of their keys' hashes, with the number of entries below.
    Branch { count: u64, children: Vec<(u8, NodeId)> },
}

const LEAF: u8 = 1;
const BRANCH: u8 = 2;

impl Node {
    /// The node's bytes, or a refusal if a key or value is longer than a field may be.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut w = Writer::default();
        match self {
            Node::Leaf(entries) => {
                w.u8(LEAF).u16(entries.len() as u16);
                for (key, value) in entries {
                    w.bytes(key).bytes(value);
                }
            }
            Node::Branch { count, children } => {
                let bitmap = children.iter().fold(0u16, |m, (nibble, _)| m | 1 << nibble);
                w.u8(BRANCH).u64(*count).u16(bitmap);
                for (_, id) in children {
                    w.fixed(&id.0);
                }
            }
        }
        w.finish()
    }

    pub fn decode(bytes: &[u8]) -> Result<Node> {
        let mut r = Reader::new(bytes, "a lane store node");
        let node = match r.u8()? {
            LEAF => Node::Leaf(decode_entries(&mut r)?),
            BRANCH => {
                let count = r.u64()?;
                let bitmap = r.u16()?;
                let mut children = Vec::with_capacity(bitmap.count_ones() as usize);
                for nibble in (0..16u8).filter(|n| bitmap & (1 << n) != 0) {
                    children.push((nibble, NodeId(r.fixed()?)));
                }
                if count <= BUCKET as u64 {
                    return Err(r.corrupt(&format!("a branch of only {count} entries")));
                }
                if children.is_empty() || count < children.len() as u64 {
                    return Err(r.corrupt(&format!("a branch of {count} entries under {} children", children.len())));
                }
                Node::Branch { count, children }
            }
            tag => return Err(r.corrupt(&format!("node tag {tag}"))),
        };
        r.end()?;
        Ok(node)
    }
}

fn decode_entries(r: &mut Reader<'_>) -> Result<Vec<Entry>> {
    let len = r.u16()? as usize;
    if len == 0 || len > MAX_LEAF {
        return Err(r.corrupt(&format!("a leaf of {len} entries")));
    }
    let mut entries: Vec<Entry> = Vec::with_capacity(len);
    for _ in 0..len {
        let key: Box<[u8]> = r.bytes()?.into();
        if entries.last().is_some_and(|(last, _)| *last >= key) {
            return Err(r.corrupt("leaf keys out of order"));
        }
        entries.push((key, r.bytes()?.into()));
    }
    Ok(entries)
}
