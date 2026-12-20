//! Every lane, retired generation and foreign entry of a store, as one value an operation can name.
//!
//! Lanes, name keys, archived names, retired generations, the slots they are in, and foreign entries are separate
//! tries. Retired generations, slots and foreign entries are kept per copy, and archived copies per name, each in a
//! trie of their own under the outer key, so listing one copy's retired generations reads only that copy's trie, and a save of one lane rewrites only
//! that lane's path.

use super::codec::{self, Reader, Writer};
use std::collections::BTreeSet;

use super::ids::{CopyId, GenId, TreeId};
use super::lane::{Binding, Lane, LaneState, Retired};
use super::name_key::NameKey;
use super::trie::{self, NodeId, NodeStore, Root};
use crate::{Error, Result};

/// What a trie's values are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nesting {
    /// Records.
    Flat,
    /// Roots of inner tries, one per outer key, whose values are records.
    Nested,
}

/// The roots of a store's lane tries, and the next unused number for a copy, a generation or a foreign entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LaneRoot {
    lanes: Root,
    names: Root,
    /// Every copy archived under a name key, so a name a person still uses after its copy closed finds that copy.
    archived: Root,
    retired: Root,
    /// Each retired generation's slot, to the generation: what a slot holds is one lookup, and two never share one.
    slots: Root,
    foreign: Root,
    next_number: u64,
}

impl Default for LaneRoot {
    fn default() -> Self {
        Self { lanes: None, names: None, archived: None, retired: None, slots: None, foreign: None, next_number: 1 }
    }
}

impl LaneRoot {
    /// A number never handed out before from this store's history.
    pub fn allocate(&mut self) -> u64 {
        let n = self.next_number;
        self.next_number += 1;
        n
    }

    pub fn lane(&self, nodes: &dyn NodeStore, copy: CopyId) -> Result<Option<Lane>> {
        trie::get(nodes, self.lanes, &copy.0.to_be_bytes())?.map(|b| codec::decode_lane(&b)).transpose()
    }

    /// Every lane, archived ones included.
    pub fn lanes(&self, nodes: &dyn NodeStore) -> Result<Vec<Lane>> {
        trie::entries(nodes, self.lanes)?.iter().map(|(_, bytes)| codec::decode_lane(bytes)).collect()
    }

    /// Stores a lane. Its name key must be free, or already its own, unless the lane is archived, which frees it. A
    /// copy's name never changes.
    pub fn put_lane(&mut self, nodes: &mut dyn NodeStore, lane: &Lane) -> Result<()> {
        if let Some(stored) = self.lane(nodes, lane.id)?.filter(|stored| stored.name_key != lane.name_key) {
            return Err(Error::Refused(format!(
                "copy {} is named {:?}; a name never changes",
                lane.id, stored.name_key
            )));
        }
        let key = lane.name_key.as_str().as_bytes();
        let holder = self.copy_named(nodes, &lane.name_key)?;
        if lane.state == LaneState::Archived {
            if holder == Some(lane.id) {
                self.names = trie::remove(nodes, self.names, key)?;
            }
            self.archived = set_nested(nodes, self.archived, key, &lane.id.0.to_be_bytes(), Some(&[]))?;
        } else {
            match holder {
                Some(other) if other != lane.id => {
                    let name = lane.name_key.as_str();
                    return Err(Error::Refused(format!("copy {other} already has the name {name:?}")));
                }
                Some(_) => {}
                None => self.names = Some(trie::insert(nodes, self.names, key, &lane.id.0.to_be_bytes())?),
            }
        }
        self.lanes = Some(trie::insert(nodes, self.lanes, &lane.id.0.to_be_bytes(), &codec::encode_lane(lane)?)?);
        Ok(())
    }

    /// The copy that holds a name key, unless that copy is archived.
    pub fn copy_named(&self, nodes: &dyn NodeStore, key: &NameKey) -> Result<Option<CopyId>> {
        let found = trie::get(nodes, self.names, key.as_str().as_bytes())?;
        found.map(|b| Ok(CopyId(u64_of(&b, "a name key's copy")?))).transpose()
    }

    /// The archived copies that had a name key, oldest first.
    pub fn archived_named(&self, nodes: &dyn NodeStore, key: &NameKey) -> Result<Vec<CopyId>> {
        let all = nested(nodes, self.archived, key.as_str().as_bytes())?;
        all.iter().map(|(id, _)| Ok(CopyId(u64_of(id, "an archived copy's id")?))).collect()
    }

    /// The copy's retired generations, oldest first.
    pub fn retired(&self, nodes: &dyn NodeStore, copy: CopyId) -> Result<Vec<Retired>> {
        let mut all = nested(nodes, self.retired, &copy.0.to_be_bytes())?;
        all.sort_by(|a, b| a.0.cmp(&b.0));
        all.into_iter().map(|(_, v)| codec::decode_retired(&v)).collect()
    }

    /// One retired generation of the copy, by its number: one path through the tries, whatever the copy's count.
    pub fn retired_generation(
        &self,
        nodes: &dyn NodeStore,
        copy: CopyId,
        generation: GenId,
    ) -> Result<Option<Retired>> {
        let Some(inner) = trie::get(nodes, self.retired, &copy.0.to_be_bytes())? else { return Ok(None) };
        let found = trie::get(nodes, Some(node_id_of(&inner)?), &generation.0.to_be_bytes())?;
        found.map(|value| codec::decode_retired(&value)).transpose()
    }

    /// The retired generation of the copy whose slot is `slot`: one lookup, whatever the copy's count.
    pub fn retired_in_slot(&self, nodes: &dyn NodeStore, copy: CopyId, slot: GenId) -> Result<Option<Retired>> {
        let Some(inner) = trie::get(nodes, self.slots, &copy.0.to_be_bytes())? else { return Ok(None) };
        let Some(generation) = trie::get(nodes, Some(node_id_of(&inner)?), &slot.0.to_be_bytes())? else {
            return Ok(None);
        };
        self.retired_generation(nodes, copy, GenId(u64_of(&generation, "a slot's generation")?))
    }

    /// Stores a retired generation and its slot together. A slot another retired generation is in is refused: two
    /// generations never share one path.
    pub fn put_retired(&mut self, nodes: &mut dyn NodeStore, copy: CopyId, retired: &Retired) -> Result<()> {
        let generation = retired.generation.id;
        if let Some(other) = self.retired_in_slot(nodes, copy, retired.slot)?
            && other.generation.id != generation
        {
            return Err(Error::Refused(format!(
                "slot {} of copy {copy} holds retired generation {}; generation {generation} cannot retire there",
                retired.slot, other.generation.id
            )));
        }
        let (copy_key, key) = (copy.0.to_be_bytes(), generation.0.to_be_bytes());
        if let Some(before) = self.retired_generation(nodes, copy, generation)?
            && before.slot != retired.slot
        {
            self.slots = set_nested(nodes, self.slots, &copy_key, &before.slot.0.to_be_bytes(), None)?;
        }
        let value = codec::encode_retired(retired)?;
        self.retired = set_nested(nodes, self.retired, &copy_key, &key, Some(&value))?;
        self.slots = set_nested(nodes, self.slots, &copy_key, &retired.slot.0.to_be_bytes(), Some(&key))?;
        Ok(())
    }

    /// Removes a retired generation and its slot together.
    pub fn remove_retired(&mut self, nodes: &mut dyn NodeStore, copy: CopyId, generation: GenId) -> Result<()> {
        let Some(retired) = self.retired_generation(nodes, copy, generation)? else { return Ok(()) };
        let copy_key = copy.0.to_be_bytes();
        self.retired = set_nested(nodes, self.retired, &copy_key, &generation.0.to_be_bytes(), None)?;
        self.slots = set_nested(nodes, self.slots, &copy_key, &retired.slot.0.to_be_bytes(), None)?;
        Ok(())
    }

    /// Entries found in the copy's area that loom did not make, in the order they were found.
    pub fn foreign(&self, nodes: &dyn NodeStore, copy: CopyId) -> Result<Vec<Binding>> {
        let all = nested(nodes, self.foreign, &copy.0.to_be_bytes())?;
        let mut found = all
            .into_iter()
            .map(|(binding, order)| Ok((u64_of(&order, "a foreign entry's order")?, codec::decode_binding(&binding)?)))
            .collect::<Result<Vec<_>>>()?;
        found.sort_by_key(|(order, _)| *order);
        Ok(found.into_iter().map(|(_, binding)| binding).collect())
    }

    /// Whether the entry is recorded as the copy's foreign entry: one lookup, however many are recorded.
    pub fn is_foreign(&self, nodes: &dyn NodeStore, copy: CopyId, entry: &Binding) -> Result<bool> {
        let Some(inner) = trie::get(nodes, self.foreign, &copy.0.to_be_bytes())? else { return Ok(false) };
        Ok(trie::get(nodes, Some(node_id_of(&inner)?), &codec::encode_binding(entry)?)?.is_some())
    }

    /// Records a foreign entry of the copy. Returns false, recording nothing, when it is recorded already.
    pub fn add_foreign(&mut self, nodes: &mut dyn NodeStore, copy: CopyId, entry: &Binding) -> Result<bool> {
        if self.is_foreign(nodes, copy, entry)? {
            return Ok(false);
        }
        let order = self.allocate().to_be_bytes();
        let key = codec::encode_binding(entry)?;
        self.foreign = set_nested(nodes, self.foreign, &copy.0.to_be_bytes(), &key, Some(&order))?;
        Ok(true)
    }

    /// Every trie the lanes keep, with whether each value of it is the root of a trie of its own.
    /// Every tree the lanes name: each generation's, live, being published or retired, and each retired generation's
    /// last capture. What git's garbage collection must keep, and what a full check reads.
    pub fn trees(&self, nodes: &dyn NodeStore) -> Result<BTreeSet<TreeId>> {
        let mut trees = BTreeSet::new();
        for (_, value) in trie::entries(nodes, self.lanes)? {
            let lane = codec::decode_lane(&value)?;
            let pending = lane.pending.iter().flat_map(|pending| pending.next.iter().chain(&pending.prior));
            trees.extend(lane.live.iter().chain(pending).map(|generation| generation.seen.clone()));
        }
        for (_, inner) in trie::entries(nodes, self.retired)? {
            for (_, value) in trie::entries(nodes, Some(node_id_of(&inner)?))? {
                let retired = codec::decode_retired(&value)?;
                trees.extend([retired.generation.seen, retired.last_capture]);
            }
        }
        Ok(trees)
    }

    pub fn tries(&self) -> [(Root, Nesting); 6] {
        [
            (self.lanes, Nesting::Flat),
            (self.names, Nesting::Flat),
            (self.archived, Nesting::Nested),
            (self.retired, Nesting::Nested),
            (self.slots, Nesting::Nested),
            (self.foreign, Nesting::Nested),
        ]
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut w = Writer::default();
        w.u8(codec::LANE_FORMAT);
        for root in [self.lanes, self.names, self.archived, self.retired, self.slots, self.foreign] {
            put_root(&mut w, root);
        }
        w.u64(self.next_number);
        w.finish()
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::new(bytes, "a lane root");
        if r.u8()? != codec::LANE_FORMAT {
            return Err(Error::Refused("the lane root is in another lane format; it is left unchanged".into()));
        }
        let (lanes, names, archived) = (get_root(&mut r)?, get_root(&mut r)?, get_root(&mut r)?);
        let (retired, slots, foreign) = (get_root(&mut r)?, get_root(&mut r)?, get_root(&mut r)?);
        let next_number = r.u64()?;
        r.end()?;
        Ok(Self { lanes, names, archived, retired, slots, foreign, next_number })
    }
}

fn nested(nodes: &dyn NodeStore, top: Root, outer: &[u8]) -> Result<Vec<trie::Entry>> {
    match trie::get(nodes, top, outer)? {
        None => Ok(vec![]),
        Some(inner) => trie::entries(nodes, Some(node_id_of(&inner)?)),
    }
}

fn set_nested(nodes: &mut dyn NodeStore, top: Root, outer: &[u8], key: &[u8], value: Option<&[u8]>) -> Result<Root> {
    let inner = trie::get(nodes, top, outer)?.map(|b| node_id_of(&b)).transpose()?;
    let inner = match value {
        Some(value) => Some(trie::insert(nodes, inner, key, value)?),
        None => trie::remove(nodes, inner, key)?,
    };
    match inner {
        Some(inner) => Ok(Some(trie::insert(nodes, top, outer, &inner.0)?)),
        None => trie::remove(nodes, top, outer),
    }
}

fn put_root(w: &mut Writer, root: Root) {
    match root {
        None => w.u8(0),
        Some(id) => w.u8(1).fixed(&id.0),
    };
}

fn get_root(r: &mut Reader<'_>) -> Result<Root> {
    match r.u8()? {
        0 => Ok(None),
        1 => Ok(Some(NodeId(r.fixed()?))),
        n => Err(r.corrupt(&format!("root marker {n}"))),
    }
}

fn node_id_of(bytes: &[u8]) -> Result<NodeId> {
    let id: [u8; 32] = bytes.try_into().map_err(|_| Error::Refused("a nested lane trie root is corrupt".into()))?;
    Ok(NodeId(id))
}

fn u64_of(bytes: &[u8], what: &str) -> Result<u64> {
    let n: [u8; 8] = bytes.try_into().map_err(|_| Error::Refused(format!("{what} is corrupt")))?;
    Ok(u64::from_be_bytes(n))
}

#[cfg(test)]
mod tests;
