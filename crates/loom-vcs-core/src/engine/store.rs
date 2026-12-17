//! The store contract. Everything above the store (the model, adopt, sync, publish) is written against this trait,
//! so the commit store can change without touching them.
//!
//! A store provides the six stores jj's repository loader needs, the git edge (import, export and the bridge
//! repository used for views and transport), provenance for commits, sync units and a consistency check.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jj_lib::backend::{Backend, CommitId};
use jj_lib::index_store::IndexStore;
use jj_lib::op_heads_store::OpHeadsStore;
use jj_lib::op_store::OpStore;
use jj_lib::submodule_store::SubmoduleStore;
use jj_lib::workspace_store::WorkspaceStore;

use crate::error::Result;

/// Which commit store a store uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// jj's git backend: commits are git objects in the store's bridge repository.
    Git,
    /// loom vcs's native store, with git as an import and export bridge. Frozen: built only with the
    /// `native-store` feature.
    #[cfg(feature = "native-store")]
    Native,
}

/// A git object id, as lowercase hex.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitId(pub String);

impl std::fmt::Display for GitId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where imported git objects come from.
#[derive(Clone, Debug)]
pub enum GitObjectSource {
    /// A git repository on this machine, read only: its hooks, filters and config never run.
    Repository(PathBuf),
}

/// One ref to import: its name in the source, and the ref that keeps it in the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportRef {
    pub source_ref: String,
    pub store_ref: String,
}

/// What an import brought in: the commit each imported ref points at.
#[derive(Clone, Debug, Default)]
pub struct ImportReport {
    pub refs: Vec<(ImportRef, CommitId)>,
}

/// How a commit's git form left the store, which freezes its export.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeftHow {
    Pushed { remote: String },
    Fetched,
    Synced,
}

/// Where objects that are absent locally are fetched from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchSource {
    Remote(String),
}

/// A position in a store's sync stream, opaque to everything but the store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreCursor(pub Vec<u8>);

/// Sync units in storage form, opaque to everything but the store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordStream(pub Vec<u8>);

/// How much a consistency check reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsckDepth {
    /// Operation heads, the newest operations and the commits their views name.
    Sample,
    /// Every operation, every view, and every object reachable from them.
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
}

pub trait Store: Send + Sync + std::fmt::Debug {
    fn kind(&self) -> BackendKind;
    /// The store's directory.
    fn root(&self) -> &Path;

    /// Everything jj's repository loader needs.
    fn backend(&self) -> Box<dyn Backend>;
    fn op_store(&self) -> Arc<dyn OpStore>;
    fn op_heads_store(&self) -> Arc<dyn OpHeadsStore>;
    fn index_store(&self) -> Arc<dyn IndexStore>;
    fn workspace_store(&self) -> Arc<dyn WorkspaceStore>;
    fn submodule_store(&self) -> Arc<dyn SubmoduleStore>;

    /// Copies the commits the refs name, with all their ancestors, into the store, and keeps each under its
    /// `store_ref`. The source is only read.
    fn import_git(&self, source: &GitObjectSource, refs: &[ImportRef]) -> Result<ImportReport>;
    /// The git commit a store commit exports to. Frozen once it has left the store.
    fn export_git(&self, commit: &CommitId) -> Result<GitId>;
    /// The bridge repository, for views and transport.
    fn git_dir(&self) -> &Path;
    /// Records that a commit's export left the store; from then on its export never changes.
    fn mark_left(&self, commit: &CommitId, how: LeftHow) -> Result<()>;

    /// Fetches objects that may be absent locally (partial clone, lazy ingest).
    fn ensure_present(&self, ids: &[GitId], from: &FetchSource) -> Result<()>;
    /// The provenance attributes recorded when the commit was written.
    fn provenance(&self, commit: &CommitId) -> Result<BTreeMap<String, String>>;

    /// Sync units: everything written since a cursor, in storage form.
    fn records_since(&self, cursor: &StoreCursor) -> Result<RecordStream>;
    fn apply_records(&self, records: RecordStream) -> Result<StoreCursor>;

    fn fsck(&self, depth: FsckDepth) -> Result<FsckReport>;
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
