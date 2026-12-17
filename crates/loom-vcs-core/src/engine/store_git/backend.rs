//! jj's git backend, wrapped so that every object it writes is flushed before the operation that refers to it is
//! visible, and every commit it writes gets its provenance recorded from the operation context.

use std::path::{Path, PathBuf};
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

use super::durable::Pending;
use super::provenance::ProvenanceLog;
use crate::engine::op_context;

#[derive(Debug)]
pub(crate) struct LoomGitBackend {
    inner: GitBackend,
    git_dir: PathBuf,
    pending: Arc<Pending>,
    provenance: Arc<ProvenanceLog>,
}

fn other(message: impl Into<String>) -> BackendError {
    BackendError::Other(message.into().into())
}

impl LoomGitBackend {
    pub(crate) fn new(
        inner: GitBackend,
        git_dir: &Path,
        pending: Arc<Pending>,
        provenance: Arc<ProvenanceLog>,
    ) -> Self {
        Self { inner, git_dir: git_dir.to_path_buf(), pending, provenance }
    }

    pub(crate) fn git(&self) -> &GitBackend {
        &self.inner
    }

    fn loose_object(&self, hex: &str) -> PathBuf {
        self.git_dir.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    /// Records a written object for the next flush. An object that was already packed has no loose file; the flush
    /// skips it.
    fn wrote(&self, hex: &str) {
        let path = self.loose_object(hex);
        if let Some(fanout) = path.parent() {
            // A new fan-out directory is itself an entry in objects/.
            self.pending.dir(fanout.parent().unwrap_or(fanout).to_path_buf());
        }
        self.pending.file(path);
    }

    /// The objects jj writes for a conflicted commit besides the commit: its synthetic root tree and what that tree
    /// holds directly (the README blob).
    fn wrote_conflict_objects(&self, id: &CommitId) -> BackendResult<()> {
        let repo = self.inner.git_repo();
        let oid = gix::ObjectId::try_from(id.as_bytes()).map_err(|e| other(e.to_string()))?;
        let commit = repo.find_commit(oid).map_err(|e| other(e.to_string()))?;
        let tree = commit.tree().map_err(|e| other(e.to_string()))?;
        self.wrote(&tree.id.to_hex().to_string());
        for entry in tree.iter() {
            let entry = entry.map_err(|e| other(e.to_string()))?;
            if entry.mode().is_blob() {
                self.wrote(&entry.oid().to_hex().to_string());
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
        self.wrote(&id.hex());
        Ok(id)
    }

    async fn read_symlink(&self, path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        self.inner.read_symlink(path, id).await
    }

    async fn write_symlink(&self, path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        let id = self.inner.write_symlink(path, target).await?;
        self.wrote(&id.hex());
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
        self.wrote(&id.hex());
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
        self.wrote(&id.hex());
        if empty_tree {
            self.wrote(&self.inner.empty_tree_id().hex());
        }
        if conflicted {
            self.wrote_conflict_objects(&id)?;
        }
        // The keep ref jj made for the commit, so the commit stays safe from git's garbage collection after a power
        // cut too. jj creates `refs/jj/keep` (and `refs/jj`) with the first keep ref, and again after a fold
        // emptied it, so their own entries are flushed as well.
        let keep_ref = self.git_dir.join("refs/jj/keep").join(id.hex());
        self.pending.file_in_tree(keep_ref, &self.git_dir.join("refs"));
        self.provenance.append(id.as_bytes(), &context.attributes).map_err(|e| other(e.to_string()))?;
        self.pending.file(self.provenance.path().to_path_buf());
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
