//! What loom-vcs remembers about publishing: what each change last sent, which changes landed, and each published
//! branch's state on its host.
//!
//! The store keeps each record as a [`Stored`] value: opaque bytes under a kind and a key, with the commits the record
//! names beside it, so the store can keep those commits alive and check them without reading the record. Only this
//! module knows the bytes, so publishing, syncing and the store never share a file.

mod codec;
mod landed;
mod memory;

pub use self::landed::Landed;
pub use self::memory::MemoryRecords;

use self::codec::{Reader, Writer};
use crate::host::PrNumber;
use crate::lanes::ids::{ChangeId, CommitId};
use crate::rule::closed_list;
use crate::{Error, Result};

closed_list! {
    pub enum RecordKind {
        Publish = "publish",
        Landing = "landing",
        Branch = "branch",
    }
}

impl RecordKind {
    /// The byte a store files the kind under. Fixed per kind, never derived from declaration order.
    pub fn tag(self) -> u8 {
        match self {
            RecordKind::Publish => 1,
            RecordKind::Landing => 2,
            RecordKind::Branch => 3,
        }
    }

    pub fn from_tag(tag: u8) -> Option<Self> {
        RecordKind::ALL.iter().copied().find(|kind| kind.tag() == tag)
    }
}

/// A record as a store holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub kind: RecordKind,
    pub key: Box<[u8]>,
    pub value: Box<[u8]>,
    /// Every commit the record names.
    pub commits: Vec<CommitId>,
}

/// A record type: its kind, its key, the commits it names, and its bytes.
pub trait Record: Sized {
    const KIND: RecordKind;
    const WHAT: &str;

    fn key(&self) -> Box<[u8]>;
    fn commits(&self) -> Vec<CommitId>;
    fn encode(&self, out: &mut Writer);
    fn decode(input: &mut Reader<'_>) -> Result<Self>;

    fn to_stored(&self) -> Result<Stored> {
        let mut out = Writer::new();
        self.encode(&mut out);
        Ok(Stored { kind: Self::KIND, key: self.key(), value: out.finish()?, commits: self.commits() })
    }

    fn from_stored(stored: &Stored) -> Result<Self> {
        if stored.kind != Self::KIND {
            return Err(Error::Refused(format!("a {} record read as a {}", stored.kind.name(), Self::KIND.name())));
        }
        let mut input = Reader::new(&stored.value, Self::WHAT)?;
        let record = Self::decode(&mut input)?;
        input.end()?;
        Ok(record)
    }
}

/// Where records live. Writing one replaces the record of the same kind and key.
pub trait RecordStore {
    fn get(&self, kind: RecordKind, key: &[u8]) -> Result<Option<Stored>>;
    /// Every record of a kind, in key order.
    fn list(&self, kind: RecordKind) -> Result<Vec<Stored>>;
    fn put(&mut self, record: Stored) -> Result<()>;
}

/// Reads one record by key, typed.
pub fn read<R: Record>(store: &(impl RecordStore + ?Sized), key: &[u8]) -> Result<Option<R>> {
    store.get(R::KIND, key)?.as_ref().map(R::from_stored).transpose()
}

/// Reads every record of a type, in key order.
pub fn read_all<R: Record>(store: &(impl RecordStore + ?Sized)) -> Result<Vec<R>> {
    store.list(R::KIND)?.iter().map(R::from_stored).collect()
}

pub fn write<R: Record>(store: &mut (impl RecordStore + ?Sized), record: &R) -> Result<()> {
    store.put(record.to_stored()?)
}

/// What `publish` last sent for a change. Keyed by the change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishRecord {
    pub change: ChangeId,
    pub remote: String,
    /// Named once, at the change's first publish, and kept for its life.
    pub branch: String,
    /// The commit the branch was last pushed to: the only head a later push may replace.
    pub sent: CommitId,
    /// The branch its pull request merges into: trunk, or the branch of the change below it.
    pub base: String,
    pub pr: Option<PrNumber>,
}

impl PublishRecord {
    pub fn key_for(change: &ChangeId) -> Box<[u8]> {
        change.as_bytes().into()
    }
}

impl Record for PublishRecord {
    const KIND: RecordKind = RecordKind::Publish;
    const WHAT: &str = "a publish record";

    fn key(&self) -> Box<[u8]> {
        Self::key_for(&self.change)
    }

    fn commits(&self) -> Vec<CommitId> {
        vec![self.sent.clone()]
    }

    fn encode(&self, out: &mut Writer) {
        out.change(&self.change)
            .str(&self.remote)
            .str(&self.branch)
            .commit(&self.sent)
            .str(&self.base)
            .option(self.pr.as_ref(), |out, pr| out.u64(pr.0));
    }

    fn decode(input: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            change: input.change()?,
            remote: input.str()?,
            branch: input.str()?,
            sent: input.commit()?,
            base: input.str()?,
            pr: input.option(|input| input.u64().map(PrNumber))?,
        })
    }
}

/// A change that landed on trunk. Keyed by the change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandingRecord {
    pub change: ChangeId,
    /// What was pushed; it stays in trunk's history, immutable.
    pub sent: CommitId,
    /// The commit trunk holds for it: `sent` itself, or the host's squash, rebase or merge commit.
    pub landed: CommitId,
    /// The change that took the work saved after `sent`, if there was any.
    pub carry: Option<ChangeId>,
}

impl LandingRecord {
    pub fn key_for(change: &ChangeId) -> Box<[u8]> {
        change.as_bytes().into()
    }
}

impl Record for LandingRecord {
    const KIND: RecordKind = RecordKind::Landing;
    const WHAT: &str = "a landing record";

    fn key(&self) -> Box<[u8]> {
        Self::key_for(&self.change)
    }

    fn commits(&self) -> Vec<CommitId> {
        vec![self.sent.clone(), self.landed.clone()]
    }

    fn encode(&self, out: &mut Writer) {
        out.change(&self.change).commit(&self.sent).commit(&self.landed).option(self.carry.as_ref(), Writer::change);
    }

    fn decode(input: &mut Reader<'_>) -> Result<Self> {
        Ok(Self {
            change: input.change()?,
            sent: input.commit()?,
            landed: input.commit()?,
            carry: input.option(Reader::change)?,
        })
    }
}

closed_list! {
    /// A published branch's state, read from its host and the remote's head.
    pub enum BranchState {
        Unpublished = "unpublished",
        Published = "published",
        /// A teammate added commits on top of what was sent.
        Shared = "shared",
        /// A teammate rewrote it.
        Replaced = "replaced",
        /// Deleted on the host without landing.
        Orphaned = "orphaned",
        /// Its pull request was closed unmerged.
        Closed = "closed",
        Landed = "landed",
    }
}

impl BranchState {
    fn tag(self) -> u8 {
        match self {
            BranchState::Unpublished => 1,
            BranchState::Published => 2,
            BranchState::Shared => 3,
            BranchState::Replaced => 4,
            BranchState::Orphaned => 5,
            BranchState::Closed => 6,
            BranchState::Landed => 7,
        }
    }
}

/// A branch this store published, as its host last showed it. Keyed by remote and branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchRecord {
    pub remote: String,
    pub branch: String,
    pub change: ChangeId,
    pub state: BranchState,
    /// The remote's head when a teammate moved it away from what was sent; kept aside, never imported.
    pub teammate_head: Option<CommitId>,
}

impl BranchRecord {
    /// A remote's name never holds a NUL byte, so the key splits back into exactly one remote and branch.
    pub fn key_for(remote: &str, branch: &str) -> Box<[u8]> {
        [remote.as_bytes(), &[0], branch.as_bytes()].concat().into()
    }
}

impl Record for BranchRecord {
    const KIND: RecordKind = RecordKind::Branch;
    const WHAT: &str = "a branch record";

    fn key(&self) -> Box<[u8]> {
        Self::key_for(&self.remote, &self.branch)
    }

    fn commits(&self) -> Vec<CommitId> {
        self.teammate_head.iter().cloned().collect()
    }

    fn encode(&self, out: &mut Writer) {
        out.str(&self.remote)
            .str(&self.branch)
            .change(&self.change)
            .u8(self.state.tag())
            .option(self.teammate_head.as_ref(), Writer::commit);
    }

    fn decode(input: &mut Reader<'_>) -> Result<Self> {
        let remote = input.str()?;
        let branch = input.str()?;
        let change = input.change()?;
        let tag = input.u8()?;
        let state = BranchState::ALL
            .iter()
            .copied()
            .find(|state| state.tag() == tag)
            .ok_or_else(|| input.corrupt(&format!("branch state {tag}")))?;
        Ok(Self { remote, branch, change, state, teammate_head: input.option(Reader::commit)? })
    }
}

#[cfg(test)]
mod tests;
