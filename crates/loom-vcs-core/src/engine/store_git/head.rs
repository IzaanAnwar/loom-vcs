//! `<store>/HEAD`, the store's one commit point: which operation and which records are current.
//!
//! Every read starts here and loads exactly what it names; nothing else says what is current. A write builds
//! everything new under names nothing reads yet, makes it durable, and only then renames a new `HEAD` in, so a crash
//! leaves the old state or the new one whole, and anything `HEAD` does not name is garbage.

use std::io::Write as _;
use std::path::Path;

use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;

use super::durable;
use crate::error::{Error, Result};
use crate::fault::kill_point;
use crate::lanes::trie::NodeId;

pub(crate) const HEAD_FILE: &str = "HEAD";
const HEAD_TMP: &str = "HEAD.tmp";

/// What `HEAD` holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoreHead {
    /// Grows by one with every write, records-only writes included, so a writer that read an older one knows.
    pub(crate) version: u64,
    /// The newest operation of the history. A records-only write keeps it.
    pub(crate) op: OperationId,
    /// The root of the records: lanes, backups, and the rest that is not history.
    pub(crate) records: Option<NodeId>,
    /// How many record nodes were on disk when the last sweep ended.
    pub(crate) swept_nodes: u64,
    /// How many record nodes were written since the last sweep: once more than are live, a sweep is due.
    pub(crate) written_since_sweep: u64,
}

impl StoreHead {
    pub(crate) fn first(op: OperationId) -> Self {
        Self { version: 0, op, records: None, swept_nodes: 0, written_since_sweep: 0 }
    }

    /// Whether more record nodes were written since the last sweep than it left on disk.
    pub(crate) fn sweep_due(&self) -> bool {
        self.written_since_sweep > self.swept_nodes
    }

    fn encode(&self) -> Vec<u8> {
        let op = self.op.as_bytes();
        let mut out = Vec::with_capacity(64 + op.len());
        out.extend(self.version.to_be_bytes());
        out.push(u8::try_from(op.len()).expect("an operation id is a hash"));
        out.extend(op);
        match &self.records {
            Some(root) => {
                out.push(1);
                out.extend(root.0);
            }
            None => out.push(0),
        }
        out.extend(self.swept_nodes.to_be_bytes());
        out.extend(self.written_since_sweep.to_be_bytes());
        out.extend(crc32fast::hash(&out).to_be_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (body, crc) = bytes.split_last_chunk::<4>()?;
        if crc32fast::hash(body) != u32::from_be_bytes(*crc) {
            return None;
        }
        let mut r = body;
        let u64_at = |b: &[u8]| u64::from_be_bytes(b.try_into().expect("eight bytes"));
        let version = u64_at(take(&mut r, 8)?);
        let op_len = take(&mut r, 1)?[0] as usize;
        let op = OperationId::from_bytes(take(&mut r, op_len)?);
        let records = match take(&mut r, 1)?[0] {
            0 => None,
            1 => Some(NodeId(take(&mut r, 32)?.try_into().expect("32 bytes"))),
            _ => return None,
        };
        let swept_nodes = u64_at(take(&mut r, 8)?);
        let written_since_sweep = u64_at(take(&mut r, 8)?);
        r.is_empty().then_some(Self { version, op, records, swept_nodes, written_since_sweep })
    }

    /// The current head. A store whose `HEAD` is missing or damaged is refused: only a hand on its files does that.
    pub(crate) fn read(root: &Path) -> Result<Self> {
        let path = root.join(HEAD_FILE);
        let bytes = std::fs::read(&path).map_err(Error::io(path.display()))?;
        Self::decode(&bytes).ok_or_else(|| Error::Engine {
            context: "reading the store's head".into(),
            message: format!("{} is damaged", path.display()),
        })
    }

    /// Makes this the current head. Everything it names must be durable already; this orders the new `HEAD` after
    /// them, renames it in, and issues the write's one barrier.
    pub(crate) fn install(&self, root: &Path) -> Result<()> {
        let tmp = root.join(HEAD_TMP);
        {
            let mut file = std::fs::File::create(&tmp).map_err(Error::io(tmp.display()))?;
            file.write_all(&self.encode()).map_err(Error::io(tmp.display()))?;
        }
        durable::sync_file(&tmp)?;
        durable::order(root)?;
        kill_point("head.rename.before");
        std::fs::rename(&tmp, root.join(HEAD_FILE)).map_err(Error::io(root.display()))?;
        kill_point("head.renamed");
        durable::sync_dir(root)?;
        kill_point("head.barrier.before");
        durable::barrier(root)
    }
}

fn take<'a>(r: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    let (head, rest) = r.split_at_checked(n)?;
    *r = rest;
    Some(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head() -> StoreHead {
        StoreHead {
            version: 7,
            op: OperationId::from_bytes(&[3; 64]),
            records: Some(NodeId([9; 32])),
            swept_nodes: 12,
            written_since_sweep: 4,
        }
    }

    #[test]
    fn a_head_reads_back_as_written_and_any_flipped_byte_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for written in [head(), StoreHead { records: None, ..head() }] {
            written.install(dir.path()).unwrap();
            assert_eq!(StoreHead::read(dir.path()).unwrap(), written);
            let bytes = written.encode();
            for at in 0..bytes.len() {
                let mut damaged = bytes.clone();
                damaged[at] ^= 1;
                assert_eq!(StoreHead::decode(&damaged), None, "byte {at}");
            }
            assert_eq!(StoreHead::decode(&bytes[..bytes.len() - 1]), None, "cut short");
        }
    }
}
