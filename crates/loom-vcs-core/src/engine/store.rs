//! The store's types that callers see, and how it shares its backend with jj.

use std::sync::Arc;

use jj_lib::backend::{Backend, CommitId};

/// Which commit store a store uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// jj's git backend: commits are git objects in the store's bridge repository.
    Git,
}

/// How much a consistency check reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsckDepth {
    /// The head, the root of its records, the newest operations and the commits their views name.
    Sample,
    /// Every operation, every view, and every object reachable from them; every record node and every tree the records
    /// name; and the operations nothing names.
    Full,
    /// As `Full`, and the commit index is rebuilt from the operation log.
    Reindex,
}

/// What a consistency check found. An empty `problems` list means the store is consistent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FsckReport {
    pub operations: u64,
    pub commits: u64,
    pub problems: Vec<String>,
    /// Operations in the store that the head's history does not name: what a write cut short between writing its
    /// operation and naming it left. Never read; listed by a full check.
    pub unnamed_operations: Vec<String>,
}

/// Hands jj a backend the store keeps a handle to: jj's repository loader takes ownership of a boxed backend, while
/// the store still needs the same instance for its git edge and durability.
#[derive(Debug)]
pub(crate) struct Shared<B: Backend>(pub(crate) Arc<B>);

#[async_trait::async_trait]
impl<B: Backend> Backend for Shared<B> {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn commit_id_length(&self) -> usize {
        self.0.commit_id_length()
    }

    fn change_id_length(&self) -> usize {
        self.0.change_id_length()
    }

    fn root_commit_id(&self) -> &CommitId {
        self.0.root_commit_id()
    }

    fn root_change_id(&self) -> &jj_lib::backend::ChangeId {
        self.0.root_change_id()
    }

    fn empty_tree_id(&self) -> &jj_lib::backend::TreeId {
        self.0.empty_tree_id()
    }

    fn concurrency(&self) -> usize {
        self.0.concurrency()
    }

    async fn read_file(
        &self,
        path: &jj_lib::repo_path::RepoPath,
        id: &jj_lib::backend::FileId,
    ) -> jj_lib::backend::BackendResult<std::pin::Pin<Box<dyn futures::AsyncRead + Send>>> {
        self.0.read_file(path, id).await
    }

    async fn write_file(
        &self,
        path: &jj_lib::repo_path::RepoPath,
        contents: &mut (dyn futures::AsyncRead + Send + Unpin),
    ) -> jj_lib::backend::BackendResult<jj_lib::backend::FileId> {
        self.0.write_file(path, contents).await
    }

    async fn read_symlink(
        &self,
        path: &jj_lib::repo_path::RepoPath,
        id: &jj_lib::backend::SymlinkId,
    ) -> jj_lib::backend::BackendResult<String> {
        self.0.read_symlink(path, id).await
    }

    async fn write_symlink(
        &self,
        path: &jj_lib::repo_path::RepoPath,
        target: &str,
    ) -> jj_lib::backend::BackendResult<jj_lib::backend::SymlinkId> {
        self.0.write_symlink(path, target).await
    }

    async fn read_copy(
        &self,
        id: &jj_lib::backend::CopyId,
    ) -> jj_lib::backend::BackendResult<jj_lib::backend::CopyHistory> {
        self.0.read_copy(id).await
    }

    async fn write_copy(
        &self,
        copy: &jj_lib::backend::CopyHistory,
    ) -> jj_lib::backend::BackendResult<jj_lib::backend::CopyId> {
        self.0.write_copy(copy).await
    }

    async fn get_related_copies(
        &self,
        copy_id: &jj_lib::backend::CopyId,
    ) -> jj_lib::backend::BackendResult<Vec<jj_lib::backend::RelatedCopy>> {
        self.0.get_related_copies(copy_id).await
    }

    async fn read_tree(
        &self,
        path: &jj_lib::repo_path::RepoPath,
        id: &jj_lib::backend::TreeId,
    ) -> jj_lib::backend::BackendResult<jj_lib::backend::Tree> {
        self.0.read_tree(path, id).await
    }

    async fn write_tree(
        &self,
        path: &jj_lib::repo_path::RepoPath,
        contents: &jj_lib::backend::Tree,
    ) -> jj_lib::backend::BackendResult<jj_lib::backend::TreeId> {
        self.0.write_tree(path, contents).await
    }

    async fn read_commit(&self, id: &CommitId) -> jj_lib::backend::BackendResult<jj_lib::backend::Commit> {
        self.0.read_commit(id).await
    }

    async fn write_commit(
        &self,
        contents: jj_lib::backend::Commit,
        sign_with: Option<&mut jj_lib::backend::SigningFn>,
    ) -> jj_lib::backend::BackendResult<(CommitId, jj_lib::backend::Commit)> {
        self.0.write_commit(contents, sign_with).await
    }

    fn get_copy_records(
        &self,
        paths: Option<&[jj_lib::repo_path::RepoPathBuf]>,
        root: &CommitId,
        head: &CommitId,
    ) -> jj_lib::backend::BackendResult<
        futures::stream::BoxStream<'_, jj_lib::backend::BackendResult<jj_lib::backend::CopyRecord>>,
    > {
        self.0.get_copy_records(paths, root, head)
    }

    async fn gc(&self, _heads: &[CommitId], _keep_newer: std::time::SystemTime) -> jj_lib::backend::BackendResult<()> {
        // Nothing is ever deleted automatically: removing objects is an explicit owner command, not the engine's.
        Err(jj_lib::backend::BackendError::Other("garbage collection is an explicit owner command".into()))
    }
}
