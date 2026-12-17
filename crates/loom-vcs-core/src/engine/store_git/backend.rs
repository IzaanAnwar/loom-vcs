//! jj's git backend, wrapped so that every object it writes is in the store before the operation that refers to it is
//! visible, and every commit it writes gets its provenance recorded from the operation context.

use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::AsyncRead;
use futures::stream::BoxStream;
use jj_lib::backend::{
    Backend, BackendError, BackendResult, ChangeId, Commit, CommitId, CopyHistory, CopyId, CopyRecord, FileId,
    RelatedCopy, SigningFn, SymlinkId, Tree, TreeId,
};
use jj_lib::git_backend::GitBackend;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};

use super::durable::Durability;
use super::provenance::ProvenanceLog;
use crate::engine::op_context;

#[derive(Debug)]
pub(crate) struct LoomGitBackend {
    inner: GitBackend,
    durability: Arc<Durability>,
    provenance: Arc<ProvenanceLog>,
}

fn other(message: impl Into<String>) -> BackendError {
    BackendError::Other(message.into().into())
}

impl LoomGitBackend {
    pub(crate) fn new(inner: GitBackend, durability: Arc<Durability>, provenance: Arc<ProvenanceLog>) -> Self {
        Self { inner, durability, provenance }
    }

    pub(crate) fn git(&self) -> &GitBackend {
        &self.inner
    }

    /// The objects jj writes for a conflicted commit besides the commit: its synthetic root tree and what that tree
    /// holds directly (the README blob).
    fn wrote_conflict_objects(&self, id: &CommitId) -> BackendResult<()> {
        let repo = self.inner.git_repo();
        let oid = gix::ObjectId::try_from(id.as_bytes()).map_err(|e| other(e.to_string()))?;
        let commit = repo.find_commit(oid).map_err(|e| other(e.to_string()))?;
        let tree = commit.tree().map_err(|e| other(e.to_string()))?;
        self.durability.object(&tree.id.to_hex().to_string());
        for entry in tree.iter() {
            let entry = entry.map_err(|e| other(e.to_string()))?;
            if entry.mode().is_blob() {
                self.durability.object(&entry.oid().to_hex().to_string());
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Backend for LoomGitBackend {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn commit_id_length(&self) -> usize {
        self.inner.commit_id_length()
    }

    fn change_id_length(&self) -> usize {
        self.inner.change_id_length()
    }

    fn root_commit_id(&self) -> &CommitId {
        self.inner.root_commit_id()
    }

    fn root_change_id(&self) -> &ChangeId {
        self.inner.root_change_id()
    }

    fn empty_tree_id(&self) -> &TreeId {
        self.inner.empty_tree_id()
    }

    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    async fn read_file(&self, path: &RepoPath, id: &FileId) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        self.inner.read_file(path, id).await
    }

    async fn write_file(
        &self,
        path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        let id = self.inner.write_file(path, contents).await?;
        self.durability.object(&id.hex());
        Ok(id)
    }

    async fn read_symlink(&self, path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        self.inner.read_symlink(path, id).await
    }

    async fn write_symlink(&self, path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        let id = self.inner.write_symlink(path, target).await?;
        self.durability.object(&id.hex());
        Ok(id)
    }

    async fn read_copy(&self, id: &CopyId) -> BackendResult<CopyHistory> {
        self.inner.read_copy(id).await
    }

    async fn write_copy(&self, copy: &CopyHistory) -> BackendResult<CopyId> {
        self.inner.write_copy(copy).await
    }

    async fn get_related_copies(&self, copy_id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        self.inner.get_related_copies(copy_id).await
    }

    async fn read_tree(&self, path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        self.inner.read_tree(path, id).await
    }

    async fn write_tree(&self, path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        let id = self.inner.write_tree(path, contents).await?;
        self.durability.object(&id.hex());
        Ok(id)
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        self.inner.read_commit(id).await
    }

    async fn write_commit(
        &self,
        contents: Commit,
        sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        let Some(context) = op_context::current() else {
            return Err(other("a commit was written outside an operation context; its provenance would be lost"));
        };
        let conflicted = !contents.root_tree.is_resolved();
        let empty_tree = contents.root_tree.iter().any(|id| id == self.inner.empty_tree_id());
        let (id, commit) = self.inner.write_commit(contents, sign_with).await?;
        // One the store already had keeps the author it has: someone else may have made the very same commit.
        let is_new = self.durability.is_unpublished(&id.hex());
        self.durability.object(&id.hex());
        if empty_tree {
            self.durability.object(&self.inner.empty_tree_id().hex());
        }
        if conflicted {
            self.wrote_conflict_objects(&id)?;
        }
        self.durability.keep_ref(&id.hex());
        if is_new {
            self.provenance.append(id.as_bytes(), &context.attributes).map_err(|e| other(e.to_string()))?;
        }
        Ok((id, commit))
    }

    fn get_copy_records(
        &self,
        paths: Option<&[RepoPathBuf]>,
        root: &CommitId,
        head: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        self.inner.get_copy_records(paths, root, head)
    }

    async fn gc(&self, _heads: &[CommitId], _keep_newer: SystemTime) -> BackendResult<()> {
        // jj's git backend would delete keep refs and run `git gc`; removing anything is an explicit owner command.
        Err(other("garbage collection is an explicit owner command"))
    }
}
