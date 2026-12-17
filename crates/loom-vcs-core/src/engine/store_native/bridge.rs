//! The git bridge of the native store.
//!
//! Export turns a native commit into a git commit. It is a pure function of the commit, so the same commit always
//! exports to the same git commit id, on any device, at any time. A commit the engine writes exports exactly as jj's
//! git backend would write it (same signature encoding and the same `change-id` header), so teammates on git or jj
//! see ordinary commits.
//!
//! Import reads git objects (never through the `git` program) and keeps them losslessly. Every imported commit and
//! tree is re-encoded the way export would write it; when that does not give back the original bytes (signed
//! commits, an `encoding` header, unusual modes, no `change-id` header), the original bytes are kept with the object
//! and export writes them back unchanged. So import then export returns every git object id unchanged.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gix::ObjectId;
use gix::objs::{CommitRef, Kind as GitKind, TreeRef, tree::EntryKind};
use jj_lib::backend::{
    BackendError, BackendResult, ChangeId, Commit, CommitId, CopyId, MillisSinceEpoch, Signature, Timestamp, Tree,
    TreeId, TreeValue,
};
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathComponentBuf;

use super::codec::{StoredCommit, StoredTree};
use super::{Kind, NativeBackend, other};

/// What git writes for an empty name or email; jj's git backend uses the same placeholder.
const EMPTY_STRING_PLACEHOLDER: &str = "JJ_EMPTY_STRING";
const CHANGE_ID_HEADER: &str = "change-id";
const CHANGE_ID_LENGTH: usize = 16;

fn git_err(context: &str) -> impl Fn(&dyn std::fmt::Display) -> BackendError + '_ {
    move |err| other(format!("{context}: {err}"))
}

fn oid(bytes: &[u8]) -> BackendResult<ObjectId> {
    ObjectId::try_from(bytes).map_err(|e| other(format!("bad git object id: {e}")))
}

fn read_raw(repo: &gix::Repository, id: ObjectId, kind: GitKind) -> BackendResult<Vec<u8>> {
    let object = repo.find_object(id).map_err(|e| git_err("reading a git object")(&e))?;
    if object.kind != kind {
        return Err(other(format!("git object {id} is a {}, expected a {kind}", object.kind)));
    }
    Ok(object.data.clone())
}

fn write_raw(repo: &gix::Repository, kind: GitKind, data: &[u8]) -> BackendResult<ObjectId> {
    use gix::objs::Write as _;
    repo.objects.write_buf(kind, data).map_err(|e| git_err("writing a git object")(&e))
}

fn encode<T: gix::objs::WriteTo>(object: &T) -> Vec<u8> {
    let mut buf = Vec::with_capacity(256);
    object.write_to(&mut buf).expect("writing to a Vec cannot fail");
    buf
}

fn signature_to_git(signature: &Signature) -> gix::actor::Signature {
    let or_placeholder = |s: &str| if s.is_empty() { EMPTY_STRING_PLACEHOLDER.to_string() } else { s.to_string() };
    gix::actor::Signature {
        name: or_placeholder(&signature.name).into(),
        email: or_placeholder(&signature.email).into(),
        time: gix::date::Time::new(
            signature.timestamp.timestamp.0.div_euclid(1000),
            signature.timestamp.tz_offset * 60,
        ),
    }
}

fn signature_from_git(signature: gix::actor::SignatureRef<'_>) -> Signature {
    let text = |b: &[u8]| {
        if b == EMPTY_STRING_PLACEHOLDER.as_bytes() { String::new() } else { String::from_utf8_lossy(b).into_owned() }
    };
    let time = signature.time().unwrap_or_default();
    Signature {
        name: text(signature.name),
        email: text(signature.email),
        timestamp: Timestamp {
            timestamp: MillisSinceEpoch(time.seconds * 1000),
            tz_offset: time.offset.div_euclid(60),
        },
    }
}

/// The change id jj gives a git commit that has no `change-id` header: derived from the commit id, so it matches
/// what jj's git backend shows for the same commit.
fn synthetic_change_id(git_id: &ObjectId) -> ChangeId {
    let bytes = git_id.as_bytes();
    ChangeId::new(bytes[bytes.len() - CHANGE_ID_LENGTH..].iter().rev().map(|b| b.reverse_bits()).collect())
}

fn tree_entry_mode(value: &TreeValue) -> EntryKind {
    match value {
        TreeValue::File { executable: true, .. } => EntryKind::BlobExecutable,
        TreeValue::File { executable: false, .. } => EntryKind::Blob,
        TreeValue::Symlink(_) => EntryKind::Link,
        TreeValue::Tree(_) => EntryKind::Tree,
        TreeValue::GitSubmodule(_) => EntryKind::Commit,
    }
}

/// The git tree export writes for `tree`, given the git id of each entry.
fn canonical_git_tree(tree: &Tree, git_ids: &[ObjectId]) -> gix::objs::Tree {
    let mut entries: Vec<gix::objs::tree::Entry> = tree
        .entries()
        .zip(git_ids)
        .map(|(entry, id)| gix::objs::tree::Entry {
            mode: tree_entry_mode(entry.value()).into(),
            filename: entry.name().as_internal_str().into(),
            oid: *id,
        })
        .collect();
    entries.sort();
    gix::objs::Tree { entries }
}

/// The git commit export writes for `commit`, given its git tree and parents.
fn canonical_git_commit(commit: &Commit, tree: ObjectId, parents: Vec<ObjectId>) -> gix::objs::Commit {
    gix::objs::Commit {
        tree,
        parents: parents.into(),
        author: signature_to_git(&commit.author),
        committer: signature_to_git(&commit.committer),
        encoding: None,
        message: commit.description.clone().into(),
        extra_headers: vec![(CHANGE_ID_HEADER.into(), commit.change_id.reverse_hex().into())],
    }
}

/// Native id to git id, for exports into a repository other than the store's own.
type FreshMap = HashMap<(Kind, Vec<u8>), Vec<u8>>;

pub(crate) struct Bridge<'a> {
    native: &'a NativeBackend,
    repo: &'a gix::Repository,
    /// For an export that must not reuse the store's recorded git ids: ids are computed afresh and kept here.
    fresh: Option<RefCell<FreshMap>>,
}

impl<'a> Bridge<'a> {
    /// A bridge to the store's own git repository; git ids are recorded in the store.
    pub(crate) fn new(native: &'a NativeBackend, repo: &'a gix::Repository) -> Self {
        Self { native, repo, fresh: None }
    }

    /// A bridge to any other git repository that recomputes every git id instead of reading recorded ones.
    pub(crate) fn fresh(native: &'a NativeBackend, repo: &'a gix::Repository) -> Self {
        Self { native, repo, fresh: Some(RefCell::new(HashMap::new())) }
    }

    fn exported(&self, kind: Kind, native: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        match &self.fresh {
            Some(map) => Ok(map.borrow().get(&(kind, native.to_vec())).cloned()),
            None => self.native.git_id(kind, native),
        }
    }

    fn record_export(&self, kind: Kind, native: &[u8], git: &[u8]) -> BackendResult<()> {
        match &self.fresh {
            Some(map) => {
                map.borrow_mut().insert((kind, native.to_vec()), git.to_vec());
                Ok(())
            }
            None => self.native.map_git(kind, native, git),
        }
    }

    // ---- export ----

    /// Writes `id` and everything it refers to into the git repository; returns the git commit id.
    pub(crate) fn export_commit(&self, id: &CommitId) -> BackendResult<ObjectId> {
        let root = jj_lib::backend::Backend::root_commit_id(self.native).clone();
        // Iterative post-order walk: histories are far deeper than any thread's stack.
        let mut stack = vec![(id.clone(), false)];
        let mut last = None;
        while let Some((id, parents_done)) = stack.pop() {
            if let Some(git) = self.exported(Kind::Commit, id.as_bytes())? {
                last = Some(oid(&git)?);
                continue;
            }
            let stored = self.native.read_stored_commit(&id)?;
            let parents: Vec<&CommitId> = stored.commit.parents.iter().filter(|p| **p != root).collect();
            if !parents_done {
                stack.push((id.clone(), true));
                stack.extend(parents.into_iter().map(|p| (p.clone(), false)));
                continue;
            }
            let git = self.export_one_commit(&stored, &parents)?;
            self.record_export(Kind::Commit, id.as_bytes(), git.as_bytes())?;
            last = Some(git);
        }
        last.ok_or_else(|| other("nothing to export"))
    }

    fn export_one_commit(&self, stored: &StoredCommit, parents: &[&CommitId]) -> BackendResult<ObjectId> {
        let tree_id = stored
            .commit
            .root_tree
            .as_resolved()
            .ok_or_else(|| other("a conflicted commit is never exported to git; resolve it first"))?;
        let tree = self.export_tree(tree_id)?;
        if let Some(raw) = &stored.git_raw {
            return write_raw(self.repo, GitKind::Commit, raw);
        }
        let mut git_parents = Vec::with_capacity(parents.len());
        for parent in parents {
            let git = self.exported(Kind::Commit, parent.as_bytes())?.ok_or_else(|| other("parent not exported"))?;
            git_parents.push(oid(&git)?);
        }
        let commit = canonical_git_commit(&stored.commit, tree, git_parents);
        self.repo.write_object(&commit).map(|id| id.detach()).map_err(|e| git_err("writing a git commit")(&e))
    }

    fn export_tree(&self, id: &TreeId) -> BackendResult<ObjectId> {
        if let Some(git) = self.exported(Kind::Tree, id.as_bytes())? {
            return oid(&git);
        }
        let stored = self.native.read_stored_tree(id)?;
        let mut ids = Vec::new();
        for entry in stored.tree.entries() {
            ids.push(match entry.value() {
                TreeValue::File { id, .. } => self.export_blob(Kind::File, id.as_bytes())?,
                TreeValue::Symlink(id) => self.export_blob(Kind::Symlink, id.as_bytes())?,
                TreeValue::Tree(id) => self.export_tree(id)?,
                TreeValue::GitSubmodule(id) => oid(id.as_bytes())?,
            });
        }
        let git = match &stored.git_raw {
            Some(raw) => write_raw(self.repo, GitKind::Tree, raw)?,
            None => self
                .repo
                .write_object(canonical_git_tree(&stored.tree, &ids))
                .map(|id| id.detach())
                .map_err(|e| git_err("writing a git tree")(&e))?,
        };
        self.record_export(Kind::Tree, id.as_bytes(), git.as_bytes())?;
        Ok(git)
    }

    fn export_blob(&self, kind: Kind, id: &[u8]) -> BackendResult<ObjectId> {
        if let Some(git) = self.exported(kind, id)? {
            return oid(&git);
        }
        let data = self.native.get(kind, id)?.ok_or_else(|| other("blob missing from the native store"))?;
        let git = self.repo.write_blob(&data).map(|id| id.detach()).map_err(|e| git_err("writing a git blob")(&e))?;
        self.record_export(kind, id, git.as_bytes())?;
        Ok(git)
    }

    // ---- import ----

    /// Imports the git commit `tip` and all its ancestors; returns the native commit id.
    pub(crate) fn import_commit(&self, tip: ObjectId) -> BackendResult<CommitId> {
        let mut stack = vec![(tip, false)];
        let mut seen = HashSet::new();
        while let Some((git, parents_done)) = stack.pop() {
            if self.native.native_id(Kind::Commit, git.as_bytes())?.is_some() {
                continue;
            }
            let raw = read_raw(self.repo, git, GitKind::Commit)?;
            let parsed = CommitRef::from_bytes(&raw, git.kind()).map_err(|e| git_err("parsing a git commit")(&e))?;
            if !parents_done {
                if !seen.insert(git) {
                    continue;
                }
                stack.push((git, true));
                stack.extend(parsed.parents().map(|p| (p, false)));
                continue;
            }
            self.import_one_commit(git, &raw, &parsed)?;
        }
        let native =
            self.native.native_id(Kind::Commit, tip.as_bytes())?.ok_or_else(|| other("import lost the tip"))?;
        Ok(CommitId::new(native))
    }

    fn import_one_commit(&self, git: ObjectId, raw: &[u8], parsed: &CommitRef<'_>) -> BackendResult<CommitId> {
        let tree = self.import_tree(parsed.tree())?;
        let mut parents = Vec::new();
        let mut git_parents = Vec::new();
        for p in parsed.parents() {
            let native =
                self.native.native_id(Kind::Commit, p.as_bytes())?.ok_or_else(|| other("parent not imported"))?;
            parents.push(CommitId::new(native));
            git_parents.push(p);
        }
        if parents.is_empty() {
            parents.push(jj_lib::backend::Backend::root_commit_id(self.native).clone());
        }
        let change_id = parsed
            .extra_headers()
            .find(CHANGE_ID_HEADER)
            .and_then(ChangeId::try_from_reverse_hex)
            .filter(|id| id.as_bytes().len() == CHANGE_ID_LENGTH)
            .unwrap_or_else(|| synthetic_change_id(&git));
        let commit = Commit {
            parents,
            predecessors: vec![],
            root_tree: Merge::resolved(tree),
            conflict_labels: Merge::resolved(String::new()),
            change_id,
            description: String::from_utf8_lossy(parsed.message).into_owned(),
            author: signature_from_git(parsed.author().map_err(|e| git_err("parsing an author")(&e))?),
            committer: signature_from_git(parsed.committer().map_err(|e| git_err("parsing a committer")(&e))?),
            secure_sig: None,
        };
        let git_tree = parsed.tree();
        let canonical = encode(&canonical_git_commit(&commit, git_tree, git_parents));
        let git_raw = (canonical != raw).then(|| raw.to_vec());
        let id = self.native.write_stored_commit(&StoredCommit { commit, git_raw })?;
        self.native.map_git(Kind::Commit, id.as_bytes(), git.as_bytes())?;
        Ok(id)
    }

    fn import_tree(&self, git: ObjectId) -> BackendResult<TreeId> {
        if let Some(native) = self.native.native_id(Kind::Tree, git.as_bytes())? {
            return Ok(TreeId::new(native));
        }
        let raw = read_raw(self.repo, git, GitKind::Tree)?;
        let parsed = TreeRef::from_bytes(&raw, git.kind()).map_err(|e| git_err("parsing a git tree")(&e))?;
        let mut entries = Vec::with_capacity(parsed.entries.len());
        let mut ids = Vec::with_capacity(parsed.entries.len());
        for entry in &parsed.entries {
            let name = std::str::from_utf8(entry.filename)
                .map_err(|_| other(format!("git tree {git} has a file name that is not UTF-8")))?;
            let name = RepoPathComponentBuf::new(name).map_err(|e| other(format!("git tree {git}: {e}")))?;
            let id = entry.oid.to_owned();
            let mode = entry.mode.value();
            let value = match mode {
                0o040000 => TreeValue::Tree(self.import_tree(id)?),
                0o120000 => TreeValue::Symlink(jj_lib::backend::SymlinkId::new(self.import_blob(Kind::Symlink, id)?)),
                0o160000 => TreeValue::GitSubmodule(CommitId::from_bytes(id.as_bytes())),
                m if m & 0o170000 == 0o100000 => TreeValue::File {
                    id: jj_lib::backend::FileId::new(self.import_blob(Kind::File, id)?),
                    executable: m == 0o100755,
                    copy_id: CopyId::placeholder(),
                },
                m => return Err(other(format!("git tree {git} has an entry with mode {m:o}"))),
            };
            entries.push((name, value));
            ids.push(id);
        }
        // The engine orders entries by name bytes; git orders directories as if they ended in '/'.
        let mut order: Vec<usize> = (0..entries.len()).collect();
        order.sort_by(|&a, &b| entries[a].0.cmp(&entries[b].0));
        if order.windows(2).any(|w| entries[w[0]].0 == entries[w[1]].0) {
            return Err(other(format!("git tree {git} names one entry twice")));
        }
        let ids: Vec<ObjectId> = order.iter().map(|&i| ids[i]).collect();
        let mut slots: Vec<Option<(RepoPathComponentBuf, TreeValue)>> = entries.into_iter().map(Some).collect();
        let entries = order.iter().map(|&i| slots[i].take().expect("each index once")).collect();
        let tree = Tree::from_sorted_entries(entries);
        let canonical = encode(&canonical_git_tree(&tree, &ids));
        let git_raw = (canonical != raw).then_some(raw);
        let id = self.native.write_stored_tree(&StoredTree { tree, git_raw })?;
        self.native.map_git(Kind::Tree, id.as_bytes(), git.as_bytes())?;
        Ok(id)
    }

    fn import_blob(&self, kind: Kind, git: ObjectId) -> BackendResult<Vec<u8>> {
        if let Some(native) = self.native.native_id(kind, git.as_bytes())? {
            return Ok(native);
        }
        let data = read_raw(self.repo, git, GitKind::Blob)?;
        let id = match kind {
            Kind::File => self.native.write_file_bytes(&data)?.to_bytes(),
            Kind::Symlink => {
                let target =
                    String::from_utf8(data).map_err(|_| other(format!("symlink {git} target is not UTF-8")))?;
                pollster::block_on(jj_lib::backend::Backend::write_symlink(
                    self.native,
                    jj_lib::repo_path::RepoPath::root(),
                    &target,
                ))?
                .to_bytes()
            }
            Kind::Tree | Kind::Commit => return Err(other("not a blob kind")),
        };
        self.native.map_git(kind, &id, git.as_bytes())?;
        Ok(id)
    }
}
