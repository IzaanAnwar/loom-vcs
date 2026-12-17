//! The native store's byte encoding of commits and trees. Version-tagged, length-prefixed, no external schema.

use jj_lib::backend::{
    ChangeId, Commit, CommitId, CopyId, FileId, MillisSinceEpoch, SecureSig, Signature, SymlinkId, Timestamp, Tree,
    TreeId, TreeValue,
};
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathComponentBuf;

const VERSION: u8 = 1;

/// A commit as the native store keeps it: the engine's commit, plus the original git bytes when an imported git
/// commit cannot be re-encoded byte for byte from the engine's fields (signatures, encodings, odd headers).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredCommit {
    pub commit: Commit,
    pub git_raw: Option<Vec<u8>>,
}

/// A tree as the native store keeps it, with the original git bytes when they are not canonical (odd modes or order).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredTree {
    pub tree: Tree,
    pub git_raw: Option<Vec<u8>>,
}

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u64(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    fn i64(&mut self, v: i64) {
        self.u64(((v << 1) ^ (v >> 63)) as u64);
    }
    fn bytes(&mut self, b: &[u8]) {
        self.u64(b.len() as u64);
        self.0.extend_from_slice(b);
    }
    fn opt_bytes(&mut self, b: Option<&[u8]>) {
        match b {
            None => self.u8(0),
            Some(b) => {
                self.u8(1);
                self.bytes(b);
            }
        }
    }
    fn signature(&mut self, s: &Signature) {
        self.bytes(s.name.as_bytes());
        self.bytes(s.email.as_bytes());
        self.i64(s.timestamp.timestamp.0);
        self.i64(i64::from(s.timestamp.tz_offset));
    }
}

#[derive(Debug, thiserror::Error)]
#[error("corrupt native object: {0}")]
pub(crate) struct DecodeError(&'static str);

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Result<u8, DecodeError> {
        let (&v, rest) = self.0.split_first().ok_or(DecodeError("truncated"))?;
        self.0 = rest;
        Ok(v)
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(v);
            }
        }
        Err(DecodeError("varint too long"))
    }
    fn i64(&mut self) -> Result<i64, DecodeError> {
        let v = self.u64()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }
    fn len(&mut self) -> Result<usize, DecodeError> {
        usize::try_from(self.u64()?).map_err(|_| DecodeError("length"))
    }
    fn bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = self.len()?;
        if n > self.0.len() {
            return Err(DecodeError("truncated bytes"));
        }
        let (b, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(b)
    }
    fn string(&mut self) -> Result<String, DecodeError> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| DecodeError("utf-8"))
    }
    fn opt_bytes(&mut self) -> Result<Option<Vec<u8>>, DecodeError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.bytes()?.to_vec())),
            _ => Err(DecodeError("option tag")),
        }
    }
    fn signature(&mut self) -> Result<Signature, DecodeError> {
        let name = self.string()?;
        let email = self.string()?;
        let millis = self.i64()?;
        let tz = i32::try_from(self.i64()?).map_err(|_| DecodeError("time zone"))?;
        Ok(Signature { name, email, timestamp: Timestamp { timestamp: MillisSinceEpoch(millis), tz_offset: tz } })
    }
    fn end(&self) -> Result<(), DecodeError> {
        if self.0.is_empty() { Ok(()) } else { Err(DecodeError("trailing bytes")) }
    }
}

pub(crate) fn encode_commit(stored: &StoredCommit) -> Vec<u8> {
    let c = &stored.commit;
    let mut w = Writer::default();
    w.u8(VERSION);
    w.u64(c.parents.len() as u64);
    for p in &c.parents {
        w.bytes(p.as_bytes());
    }
    w.u64(c.root_tree.as_slice().len() as u64);
    for t in c.root_tree.iter() {
        w.bytes(t.as_bytes());
    }
    w.u64(c.conflict_labels.as_slice().len() as u64);
    for l in c.conflict_labels.iter() {
        w.bytes(l.as_bytes());
    }
    w.bytes(c.change_id.as_bytes());
    w.bytes(c.description.as_bytes());
    w.signature(&c.author);
    w.signature(&c.committer);
    match &c.secure_sig {
        None => w.u8(0),
        Some(sig) => {
            w.u8(1);
            w.bytes(&sig.data);
            w.bytes(&sig.sig);
        }
    }
    w.opt_bytes(stored.git_raw.as_deref());
    w.0
}

pub(crate) fn decode_commit(data: &[u8]) -> Result<StoredCommit, DecodeError> {
    let mut r = Reader(data);
    if r.u8()? != VERSION {
        return Err(DecodeError("version"));
    }
    let n = r.len()?;
    let parents = (0..n).map(|_| r.bytes().map(CommitId::from_bytes)).collect::<Result<Vec<_>, _>>()?;
    let n = r.len()?;
    let trees = (0..n).map(|_| r.bytes().map(TreeId::from_bytes)).collect::<Result<Vec<_>, _>>()?;
    let n = r.len()?;
    let labels = (0..n).map(|_| r.string()).collect::<Result<Vec<_>, _>>()?;
    let change_id = ChangeId::from_bytes(r.bytes()?);
    let description = r.string()?;
    let author = r.signature()?;
    let committer = r.signature()?;
    let secure_sig = match r.u8()? {
        0 => None,
        1 => Some(SecureSig { data: r.bytes()?.to_vec(), sig: r.bytes()?.to_vec() }),
        _ => return Err(DecodeError("signature tag")),
    };
    let git_raw = r.opt_bytes()?;
    r.end()?;
    if trees.is_empty() || trees.len() % 2 == 0 {
        return Err(DecodeError("tree term count"));
    }
    let commit = Commit {
        parents,
        predecessors: vec![],
        root_tree: Merge::from_vec(trees),
        conflict_labels: if labels.is_empty() { Merge::resolved(String::new()) } else { Merge::from_vec(labels) },
        change_id,
        description,
        author,
        committer,
        secure_sig,
    };
    Ok(StoredCommit { commit, git_raw })
}

const FILE: u8 = 1;
const FILE_EXEC: u8 = 2;
const SYMLINK: u8 = 3;
const TREE: u8 = 4;
const SUBMODULE: u8 = 5;

pub(crate) fn encode_tree(stored: &StoredTree) -> Vec<u8> {
    let mut w = Writer::default();
    w.u8(VERSION);
    let entries: Vec<_> = stored.tree.entries().collect();
    w.u64(entries.len() as u64);
    for entry in entries {
        w.bytes(entry.name().as_internal_str().as_bytes());
        match entry.value() {
            TreeValue::File { id, executable, copy_id } => {
                w.u8(if *executable { FILE_EXEC } else { FILE });
                w.bytes(id.as_bytes());
                w.bytes(copy_id.as_bytes());
            }
            TreeValue::Symlink(id) => {
                w.u8(SYMLINK);
                w.bytes(id.as_bytes());
            }
            TreeValue::Tree(id) => {
                w.u8(TREE);
                w.bytes(id.as_bytes());
            }
            TreeValue::GitSubmodule(id) => {
                w.u8(SUBMODULE);
                w.bytes(id.as_bytes());
            }
        }
    }
    w.opt_bytes(stored.git_raw.as_deref());
    w.0
}

pub(crate) fn decode_tree(data: &[u8]) -> Result<StoredTree, DecodeError> {
    let mut r = Reader(data);
    if r.u8()? != VERSION {
        return Err(DecodeError("version"));
    }
    let n = r.len()?;
    let mut entries = Vec::with_capacity(n);
    for _ in 0..n {
        let name = RepoPathComponentBuf::new(r.string()?).map_err(|_| DecodeError("tree entry name"))?;
        let value = match r.u8()? {
            tag @ (FILE | FILE_EXEC) => TreeValue::File {
                id: FileId::from_bytes(r.bytes()?),
                executable: tag == FILE_EXEC,
                copy_id: CopyId::from_bytes(r.bytes()?),
            },
            SYMLINK => TreeValue::Symlink(SymlinkId::from_bytes(r.bytes()?)),
            TREE => TreeValue::Tree(TreeId::from_bytes(r.bytes()?)),
            SUBMODULE => TreeValue::GitSubmodule(CommitId::from_bytes(r.bytes()?)),
            _ => return Err(DecodeError("tree entry kind")),
        };
        entries.push((name, value));
    }
    let git_raw = r.opt_bytes()?;
    r.end()?;
    Ok(StoredTree { tree: Tree::from_sorted_entries(entries), git_raw })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(millis: i64) -> Signature {
        Signature {
            name: "A Person".into(),
            email: "a@example.com".into(),
            timestamp: Timestamp { timestamp: MillisSinceEpoch(millis), tz_offset: -330 },
        }
    }

    #[test]
    fn commits_round_trip_with_and_without_git_bytes() {
        let commit = Commit {
            parents: vec![CommitId::from_bytes(&[1; 64]), CommitId::from_bytes(&[2; 64])],
            predecessors: vec![],
            root_tree: Merge::from_vec(vec![
                TreeId::from_bytes(&[3; 64]),
                TreeId::from_bytes(&[4; 64]),
                TreeId::from_bytes(&[5; 64]),
            ]),
            conflict_labels: Merge::from_vec(vec!["a".to_string(), "base".to_string(), "b".to_string()]),
            change_id: ChangeId::from_bytes(&[9; 16]),
            description: "multi\nline ✓\n".into(),
            author: sig(-1_000),
            committer: sig(1_700_000_000_000),
            secure_sig: Some(SecureSig { data: b"data".to_vec(), sig: b"sig".to_vec() }),
        };
        for git_raw in [None, Some(b"tree 0\n".to_vec())] {
            let stored = StoredCommit { commit: commit.clone(), git_raw };
            assert_eq!(decode_commit(&encode_commit(&stored)).unwrap(), stored);
        }
    }

    #[test]
    fn trees_round_trip_every_entry_kind() {
        let name = |s: &str| RepoPathComponentBuf::new(s).unwrap();
        let tree = Tree::from_sorted_entries(vec![
            (
                name("a"),
                TreeValue::File { id: FileId::from_bytes(&[1; 64]), executable: false, copy_id: CopyId::placeholder() },
            ),
            (
                name("b"),
                TreeValue::File { id: FileId::from_bytes(&[2; 64]), executable: true, copy_id: CopyId::placeholder() },
            ),
            (name("c"), TreeValue::Symlink(SymlinkId::from_bytes(&[3; 64]))),
            (name("d"), TreeValue::Tree(TreeId::from_bytes(&[4; 64]))),
            (name("e"), TreeValue::GitSubmodule(CommitId::from_bytes(&[5; 20]))),
        ]);
        let stored = StoredTree { tree, git_raw: Some(vec![0, 1, 2]) };
        assert_eq!(decode_tree(&encode_tree(&stored)).unwrap(), stored);
    }

    #[test]
    fn corrupt_bytes_are_refused_not_misread() {
        let stored = StoredTree { tree: Tree::from_sorted_entries(vec![]), git_raw: None };
        let mut bytes = encode_tree(&stored);
        bytes.push(7);
        assert!(decode_tree(&bytes).is_err());
        assert!(decode_commit(&[VERSION, 0xff]).is_err());
        assert!(decode_commit(&[]).is_err());
    }
}
