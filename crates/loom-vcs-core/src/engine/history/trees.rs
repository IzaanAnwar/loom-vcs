//! Trees for lane code over jj's merged trees, conflicts kept as data.
//!
//! A tree's id is what git can reach, so one mechanism, git's, keeps every tree a lane names:
//! - a resolved tree is its git tree id;
//! - a conflicted one is a flag byte and the id of a *conflict tree*: a git tree whose entries `0` to `n-1` are the
//!   merge's terms (adds and removes, alternating) and whose `arity` blob says `n`. Labels stay out of the id, and
//!   the merge is simplified first, so equal content always has one id: an edit back to the base gives the base's id,
//!   and a save of it publishes nothing.

use std::sync::Arc;

use futures::StreamExt as _;
use jj_lib::backend::{CommitId, CopyId as JjCopyId, MergedTreeValue, TreeValue};
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf, RepoPathComponentBuf};
use jj_lib::store::Store;

use super::markers;
use crate::engine::store_git::block_on;
use crate::error::{EngineContext as _, Error, Result};
use crate::lanes::history::{File, FileKind, Trees};
use crate::lanes::ids::TreeId;

/// The first byte of a conflicted tree's id, followed by its conflict tree's git id; a resolved tree's id is its git id
/// alone. The lengths differ, so a resolved tree whose git id starts with this byte is never taken for a conflict.
const CONFLICTED: u8 = 1;
const GIT_ID_LEN: usize = 20;
/// The conflict tree's entry holding the number of terms.
const ARITY: &str = "arity";

/// Lane trees over a store's commit store.
pub(crate) struct JjTrees {
    store: Arc<Store>,
}

impl JjTrees {
    pub(crate) fn new(store: Arc<Store>) -> Self {
        Self { store }
    }

    /// The merged tree an id names.
    pub(crate) fn merged(&self, id: &TreeId) -> Result<MergedTree> {
        let git_tree = git_tree_of(id)?;
        if conflict_tree_of(id).is_some() {
            let terms = self.read_conflict_tree(&git_tree)?;
            return Ok(MergedTree::new(self.store.clone(), terms, ConflictLabels::unlabeled()));
        }
        Ok(MergedTree::resolved(self.store.clone(), git_tree))
    }

    /// The id of a merged tree, simplified first so that equal content has one id.
    pub(crate) fn intern(&self, tree: &MergedTree) -> Result<TreeId> {
        let terms = tree.tree_ids().simplify();
        let id = match terms.as_resolved() {
            Some(resolved) => resolved.as_bytes().to_vec(),
            None => [&[CONFLICTED][..], self.write_conflict_tree(&terms)?.as_bytes()].concat(),
        };
        TreeId::new(&id)
    }

    fn write_conflict_tree(&self, terms: &Merge<jj_lib::backend::TreeId>) -> Result<jj_lib::backend::TreeId> {
        let root = RepoPath::root();
        let arity = terms.iter().len().to_string();
        let arity = block_on(self.store.write_file(root, &mut arity.as_bytes())).ctx("writing a conflict's arity")?;
        let mut entries: Vec<(String, TreeValue)> =
            terms.iter().enumerate().map(|(n, term)| (n.to_string(), TreeValue::Tree(term.clone()))).collect();
        entries
            .push((ARITY.into(), TreeValue::File { id: arity, executable: false, copy_id: JjCopyId::placeholder() }));
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let entries = entries
            .into_iter()
            .map(|(name, value)| Ok((RepoPathComponentBuf::new(name).ctx("naming a conflict term")?, value)))
            .collect::<Result<Vec<_>>>()?;
        let tree = jj_lib::backend::Tree::from_sorted_entries(entries);
        Ok(block_on(self.store.write_tree(root, tree)).ctx("writing a conflict tree")?.id().clone())
    }

    fn read_conflict_tree(&self, id: &jj_lib::backend::TreeId) -> Result<Merge<jj_lib::backend::TreeId>> {
        let corrupt = || Error::Refused(format!("conflict tree {} is corrupt", id.hex()));
        let tree = block_on(self.store.get_tree(RepoPathBuf::root(), id)).ctx("reading a conflict tree")?;
        let arity = match tree.value(RepoPathComponentBuf::new(ARITY).ctx("naming the arity")?.as_ref()) {
            Some(TreeValue::File { id, .. }) => {
                let text = read_bytes(&self.store, RepoPath::root(), id)?;
                std::str::from_utf8(&text).ok().and_then(|n| n.parse::<usize>().ok()).ok_or_else(corrupt)?
            }
            _ => return Err(corrupt()),
        };
        if arity < 3 || arity.is_multiple_of(2) || tree.data().names().count() != arity + 1 {
            return Err(corrupt());
        }
        let mut terms = Vec::with_capacity(arity);
        for n in 0..arity {
            match tree.value(RepoPathComponentBuf::new(n.to_string()).ctx("naming a conflict term")?.as_ref()) {
                Some(TreeValue::Tree(term)) => terms.push(term.clone()),
                _ => return Err(corrupt()),
            }
        }
        Ok(Merge::from_vec(terms))
    }

    /// What a tree holds at a path, or `None` when nothing or a directory is there. A conflict is its file with
    /// markers.
    fn file_of(&self, path: &RepoPath, value: &MergedTreeValue) -> Result<Option<File>> {
        let Some(value) = value.as_resolved() else {
            let file = markers::materialize(&self.store, path, value)?;
            let kind = if file.executable { FileKind::Executable } else { FileKind::Normal };
            return Ok(Some(File { kind, bytes: file.bytes.into() }));
        };
        Ok(match value {
            None | Some(TreeValue::Tree(_)) => None,
            Some(TreeValue::File { id, executable, .. }) => {
                let kind = if *executable { FileKind::Executable } else { FileKind::Normal };
                Some(File { kind, bytes: read_bytes(&self.store, path, id)?.into() })
            }
            Some(TreeValue::Symlink(id)) => {
                let target = block_on(self.store.read_symlink(path, id)).ctx("reading a symbolic link")?;
                Some(File { kind: FileKind::Symlink, bytes: target.into_bytes().into() })
            }
            Some(TreeValue::GitSubmodule(id)) => Some(File { kind: FileKind::Gitlink, bytes: id.as_bytes().into() }),
        })
    }

    fn value_of(&self, path: &RepoPath, file: &File) -> Result<TreeValue> {
        let write = |bytes: &[u8]| block_on(self.store.write_file(path, &mut &bytes[..])).ctx("writing a file");
        Ok(match file.kind {
            FileKind::Normal | FileKind::Executable => TreeValue::File {
                id: write(&file.bytes)?,
                executable: file.kind == FileKind::Executable,
                copy_id: JjCopyId::placeholder(),
            },
            FileKind::Symlink => {
                let target = std::str::from_utf8(&file.bytes).map_err(|_| {
                    Error::Refused(format!("the link {} names no UTF-8 path", path.as_internal_file_string()))
                })?;
                TreeValue::Symlink(block_on(self.store.write_symlink(path, target)).ctx("writing a symbolic link")?)
            }
            FileKind::Gitlink => TreeValue::GitSubmodule(
                (file.bytes.len() == self.store.commit_id_length())
                    .then(|| CommitId::from_bytes(&file.bytes))
                    .ok_or_else(|| Error::Refused(format!("{} pins no commit id", path.as_internal_file_string())))?,
            ),
        })
    }
}

/// The git tree that keeps what `id` names reachable: the tree itself, or the conflict tree whose entries are its
/// terms.
pub(crate) fn git_tree_of(id: &TreeId) -> Result<jj_lib::backend::TreeId> {
    git_tree_id(conflict_tree_of(id).unwrap_or(id.as_bytes()))
}

/// The conflict tree's git id, when `id` names a conflict.
fn conflict_tree_of(id: &TreeId) -> Option<&[u8]> {
    match id.as_bytes() {
        [CONFLICTED, conflict @ ..] if conflict.len() == GIT_ID_LEN => Some(conflict),
        _ => None,
    }
}

fn git_tree_id(bytes: &[u8]) -> Result<jj_lib::backend::TreeId> {
    if bytes.len() != GIT_ID_LEN {
        return Err(Error::Refused(format!("a tree id of {} bytes names no git tree", bytes.len())));
    }
    Ok(jj_lib::backend::TreeId::from_bytes(bytes))
}

fn read_bytes(store: &Store, path: &RepoPath, id: &jj_lib::backend::FileId) -> Result<Vec<u8>> {
    let mut reader = block_on(store.read_file(path, id)).ctx("reading a file")?;
    let mut bytes = vec![];
    block_on(futures::AsyncReadExt::read_to_end(&mut reader, &mut bytes)).ctx("reading a file")?;
    Ok(bytes)
}

fn repo_path(path: &str) -> Result<RepoPathBuf> {
    RepoPathBuf::from_internal_string(path).ctx("reading a path")
}

fn kind_of(value: &MergedTreeValue) -> Option<FileKind> {
    match value.as_resolved() {
        None => Some(FileKind::Normal),
        Some(None | Some(TreeValue::Tree(_))) => None,
        Some(Some(TreeValue::File { executable: true, .. })) => Some(FileKind::Executable),
        Some(Some(TreeValue::File { executable: false, .. })) => Some(FileKind::Normal),
        Some(Some(TreeValue::Symlink(_))) => Some(FileKind::Symlink),
        Some(Some(TreeValue::GitSubmodule(_))) => Some(FileKind::Gitlink),
    }
}

impl Trees for JjTrees {
    fn empty_tree(&mut self) -> Result<TreeId> {
        TreeId::new(self.store.empty_tree_id().as_bytes())
    }

    fn file(&self, tree: &TreeId, path: &str) -> Result<Option<File>> {
        let path = repo_path(path)?;
        let value = block_on(self.merged(tree)?.path_value(&path)).ctx("reading a path")?;
        self.file_of(&path, &value)
    }

    fn edit(&mut self, base: &TreeId, edits: &[(String, Option<File>)]) -> Result<TreeId> {
        let base = self.merged(base)?;
        let mut builder = MergedTreeBuilder::new(base.clone());
        for (path, file) in edits {
            let path = repo_path(path)?;
            let conflict = match file {
                Some(file) if base.has_conflict() && matches!(file.kind, FileKind::Normal | FileKind::Executable) => {
                    let value = block_on(base.path_value(&path)).ctx("reading a path")?;
                    (!value.is_resolved()).then_some((value, file))
                }
                _ => None,
            };
            match conflict {
                Some((value, file)) => {
                    let executable = file.kind == FileKind::Executable;
                    let parsed = markers::parse(&self.store, &path, &value, &file.bytes, executable)?;
                    builder.set_or_remove_merge(path, parsed).ctx("updating a conflict")?;
                }
                None => {
                    let value = file.as_ref().map(|file| self.value_of(&path, file)).transpose()?;
                    builder.set_or_remove(path, value);
                }
            }
        }
        let written = block_on(builder.write_tree()).ctx("writing a tree")?;
        let tree =
            if written.has_conflict() { block_on(written.resolve()).ctx("simplifying a tree")? } else { written };
        self.intern(&tree)
    }

    fn diff(&self, from: &TreeId, to: &TreeId) -> Result<Vec<(String, Option<File>)>> {
        let (from, to) = (self.merged(from)?, self.merged(to)?);
        let mut stream = from.diff(&to, &EverythingMatcher);
        let mut out = vec![];
        while let Some(entry) = block_on(stream.next()) {
            let values = entry.values.ctx("comparing trees")?;
            if kind_of(&values.after).is_none() && kind_of(&values.before).is_none() {
                continue;
            }
            out.push((entry.path.as_internal_file_string().to_owned(), self.file_of(&entry.path, &values.after)?));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    fn markers_left(&self, base: &TreeId, edited: &TreeId) -> Result<Vec<String>> {
        let (base, edited) = (self.merged(base)?, self.merged(edited)?);
        let mut conflicts = base.conflicts();
        let mut left = vec![];
        while let Some((path, value)) = block_on(conflicts.next()) {
            let value = value.ctx("listing conflicts")?;
            let now = block_on(edited.path_value(&path)).ctx("reading a path")?;
            let Some(Some(TreeValue::File { id, .. })) = now.as_resolved() else { continue };
            let marker_len = markers::materialize(&self.store, &path, &value)?.marker_len;
            if marker_len > 0 && markers::has_marker_lines(&read_bytes(&self.store, &path, id)?, marker_len) {
                left.push(path.as_internal_file_string().to_owned());
            }
        }
        Ok(left)
    }

    fn paths(&self, tree: &TreeId) -> Result<Vec<(String, FileKind)>> {
        let mut stream = self.merged(tree)?.entries();
        let mut out = vec![];
        while let Some((path, value)) = block_on(stream.next()) {
            if let Some(kind) = kind_of(&value.ctx("listing a tree")?) {
                out.push((path.as_internal_file_string().to_owned(), kind));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
