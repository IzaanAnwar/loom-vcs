//! The store on jj's git backend: commits, trees and blobs are git objects in a bare repository that is never
//! colocated with a clone and never has a working tree; jj's operation log, views and index sit beside it.

pub(crate) mod durable;
pub(crate) mod object_copy;
pub(crate) mod op_heads;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jj_lib::backend::{Backend, BackendInitError, CommitId};
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::default_submodule_store::DefaultSubmoduleStore;
use jj_lib::git_backend::{GitBackend, GitBackendSettings};
use jj_lib::index_store::IndexStore;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::OpHeadsStore;
use jj_lib::op_store::{OpStore, RootOperationData};
use jj_lib::settings::UserSettings;
use jj_lib::signing::Signer;
use jj_lib::simple_op_store::SimpleOpStore;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use jj_lib::store_factories::StoreInitializers;
use jj_lib::submodule_store::SubmoduleStore;
use jj_lib::workspace_store::WorkspaceStore;

use self::op_heads::LoomOpHeadsStore;
use super::store::{
    BackendKind, FetchSource, FsckDepth, FsckReport, GitId, GitObjectSource, ImportRef, ImportReport, LeftHow,
    RecordStream, Shared, Store, StoreCursor,
};
use crate::error::{EngineContext as _, Error, Result};
use crate::git_cmd;

/// Directory of jj's stores inside a store.
pub(crate) const REPO_DIR: &str = "repo";
/// The bare git repository.
pub(crate) const GIT_DIR: &str = "git";

pub(crate) fn git_backend_settings(settings: &UserSettings) -> GitBackendSettings {
    GitBackendSettings {
        git_executable: PathBuf::from("git"),
        write_change_id_header: true,
        user_name: settings.user_name().to_string(),
        user_email: settings.user_email().to_string(),
    }
}

pub(crate) fn block_on<F: std::future::Future>(f: F) -> F::Output {
    pollster::block_on(f)
}

type BackendInit<'a> = &'a dyn Fn(&UserSettings, &Path) -> Result<Box<dyn Backend>, BackendInitError>;

/// Creates jj's stores under `<root>/repo` around a commit backend: the operation store, the operation heads (with
/// kill points), the index, the workspace store and the submodule store.
pub(crate) fn init_jj_stores(root: &Path, settings: &UserSettings, backend: BackendInit<'_>) -> Result<()> {
    let repo_dir = root.join(REPO_DIR);
    std::fs::create_dir_all(&repo_dir).map_err(Error::io(repo_dir.display()))?;
    let init = StoreInitializers {
        backend,
        workspace_store: &|_, path| Ok(Box::new(SimpleWorkspaceStore::init(path)?)),
        op_store: &|_, path, root_data| Ok(Box::new(SimpleOpStore::init(path, root_data)?)),
        op_heads_store: &|_, path, root_op| {
            Ok(Box::new(LoomOpHeadsStore::init(path, root_op).map_err(|e| BackendInitError(e.into()))?))
        },
        index_store: &|_, path| Ok(Box::new(DefaultIndexStore::init(path).map_err(|e| BackendInitError(e.into()))?)),
        submodule_store: &|_, path| Ok(Box::new(DefaultSubmoduleStore::init(path))),
    };
    block_on(init.init_repo(settings, &repo_dir, Signer::new(None, vec![]))).ctx("creating the store")?;
    Ok(())
}

/// jj's stores other than the commit backend, loaded from `<root>/repo`.
#[derive(Clone)]
pub(crate) struct JjStores {
    pub(crate) op_store: Arc<SimpleOpStore>,
    pub(crate) op_heads: Arc<LoomOpHeadsStore>,
    pub(crate) index: Arc<DefaultIndexStore>,
    pub(crate) workspace: Arc<SimpleWorkspaceStore>,
    pub(crate) submodule: Arc<DefaultSubmoduleStore>,
}

impl std::fmt::Debug for JjStores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JjStores").finish_non_exhaustive()
    }
}

impl JjStores {
    pub(crate) fn load(root: &Path, root_commit_id: &CommitId) -> Result<Self> {
        let repo_dir = root.join(REPO_DIR);
        let root_data = RootOperationData { root_commit_id: root_commit_id.clone() };
        Ok(Self {
            op_store: Arc::new(SimpleOpStore::load(&repo_dir.join("op_store"), root_data)),
            op_heads: Arc::new(LoomOpHeadsStore::load(&repo_dir.join("op_heads"))),
            index: Arc::new(DefaultIndexStore::load(&repo_dir.join("index"))),
            workspace: Arc::new(
                SimpleWorkspaceStore::load(&repo_dir.join("workspace_store")).ctx("loading the workspace store")?,
            ),
            submodule: Arc::new(DefaultSubmoduleStore::load(&repo_dir.join("submodule_store"))),
        })
    }
}

/// The commit backend's name as recorded in `<root>/repo/store/type`.
pub(crate) fn recorded_backend(root: &Path) -> Result<String> {
    let path = root.join(REPO_DIR).join("store").join("type");
    std::fs::read_to_string(&path).map_err(Error::io(path.display()))
}

#[derive(Debug)]
pub(crate) struct GitStore {
    root: PathBuf,
    git_dir: PathBuf,
    backend: Arc<GitBackend>,
    stores: JjStores,
}

impl GitStore {
    /// Creates a store in `root`, which must not exist yet.
    pub(crate) fn init(root: &Path, settings: &UserSettings) -> Result<()> {
        let git_dir = root.join(GIT_DIR);
        std::fs::create_dir_all(root).map_err(Error::io(root.display()))?;
        gix::init_bare(&git_dir).ctx("creating the store's git repository")?;
        // Recorded relative to jj's store directory (`<root>/repo/store`), so the store opens from any working
        // directory and a copied store uses its own git repository.
        let target = Path::new("..").join("..").join(GIT_DIR);
        init_jj_stores(root, settings, &|s, store_path| {
            Ok(Box::new(
                GitBackend::init_external(&git_backend_settings(s), store_path, &target)
                    .map_err(|e| BackendInitError(e))?,
            ))
        })
    }

    pub(crate) fn open(root: &Path, settings: &UserSettings) -> Result<Self> {
        let store_path = root.join(REPO_DIR).join("store");
        let backend =
            Arc::new(GitBackend::load(&git_backend_settings(settings), &store_path).ctx("loading the git backend")?);
        let stores = JjStores::load(root, backend.root_commit_id())?;
        Ok(Self { root: root.to_path_buf(), git_dir: root.join(GIT_DIR), backend, stores })
    }

    pub(crate) fn git_backend(&self) -> &GitBackend {
        &self.backend
    }
}

fn unavailable(what: &str) -> Error {
    Error::Unavailable(format!("{what} is not available on this store yet"))
}

impl Store for GitStore {
    fn kind(&self) -> BackendKind {
        BackendKind::Git
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn backend(&self) -> Box<dyn Backend> {
        Box::new(Shared(self.backend.clone()))
    }

    fn op_store(&self) -> Arc<dyn OpStore> {
        self.stores.op_store.clone()
    }

    fn op_heads_store(&self) -> Arc<dyn OpHeadsStore> {
        self.stores.op_heads.clone()
    }

    fn index_store(&self) -> Arc<dyn IndexStore> {
        self.stores.index.clone()
    }

    fn workspace_store(&self) -> Arc<dyn WorkspaceStore> {
        self.stores.workspace.clone()
    }

    fn submodule_store(&self) -> Arc<dyn SubmoduleStore> {
        self.stores.submodule.clone()
    }

    fn import_git(&self, source: &GitObjectSource, refs: &[ImportRef]) -> Result<ImportReport> {
        let GitObjectSource::Repository(path) = source;
        let repo = crate::engine::bridge::open_git_readonly(path)?;
        let mut report = ImportReport::default();
        for import in refs {
            let tip = repo
                .find_reference(import.source_ref.as_str())
                .ctx("finding the git ref")?
                .peel_to_commit()
                .ctx("peeling the git ref to a commit")?
                .id;
            // jj's git backend reads commits from the store's own repository, so the objects are copied there, read
            // through gix: git itself never runs on the clone.
            object_copy::copy_reachable(&repo, &self.git_dir, tip, &[])?;
            git_cmd::run(&self.git_dir, ["update-ref", import.store_ref.as_str(), &tip.to_string()])?;
            report.refs.push((import.clone(), CommitId::from_bytes(tip.as_bytes())));
        }
        let ids: Vec<&CommitId> = report.refs.iter().map(|(_, id)| id).collect();
        self.backend.import_head_commits(ids).ctx("recording the imported commits")?;
        Ok(report)
    }

    fn export_git(&self, commit: &CommitId) -> Result<GitId> {
        // The commit is a git commit already, so its export is itself and can never drift.
        Ok(GitId(commit.hex()))
    }

    fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    fn mark_left(&self, _commit: &CommitId, _how: LeftHow) -> Result<()> {
        // Export is the identity here, so an export that left is frozen by construction.
        Ok(())
    }

    fn ensure_present(&self, _ids: &[GitId], _from: &FetchSource) -> Result<()> {
        Err(unavailable("fetching absent objects"))
    }

    fn provenance(&self, _commit: &CommitId) -> Result<BTreeMap<String, String>> {
        Err(unavailable("commit provenance"))
    }

    fn records_since(&self, _cursor: &StoreCursor) -> Result<RecordStream> {
        Err(unavailable("sync records"))
    }

    fn apply_records(&self, _records: RecordStream) -> Result<StoreCursor> {
        Err(unavailable("sync records"))
    }

    fn fsck(&self, _depth: FsckDepth) -> Result<FsckReport> {
        Err(unavailable("fsck"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::model::settings::user_settings;
    use crate::engine::{Identity, StoreOptions};

    fn store() -> (tempfile::TempDir, GitStore) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let opts = StoreOptions {
            identity: Identity { name: "T".into(), email: "t@example.com".into() },
            fixed_time: Some("2026-01-02T03:04:05Z".into()),
            id_seed: Some(1),
        };
        let settings = user_settings(&opts).unwrap();
        GitStore::init(&root, &settings).unwrap();
        let store = GitStore::open(&root, &settings).unwrap();
        (dir, store)
    }

    #[test]
    fn the_engine_can_never_garbage_collect_the_store() {
        let (_dir, store) = store();
        let backend = store.backend();
        assert!(block_on(backend.gc(&[], std::time::SystemTime::UNIX_EPOCH)).is_err());
    }

    #[test]
    fn capabilities_this_store_lacks_are_refused_by_name() {
        let (_dir, store) = store();
        let remote = FetchSource::Remote("origin".into());
        assert!(matches!(store.ensure_present(&[], &remote), Err(Error::Unavailable(_))));
        assert!(matches!(store.records_since(&StoreCursor::default()), Err(Error::Unavailable(_))));
        assert!(matches!(store.apply_records(RecordStream::default()), Err(Error::Unavailable(_))));
    }

    #[test]
    fn export_is_the_identity_on_the_git_backend() {
        let (_dir, store) = store();
        let id = CommitId::from_hex("0123456789abcdef0123456789abcdef01234567");
        assert_eq!(store.export_git(&id).unwrap(), GitId("0123456789abcdef0123456789abcdef01234567".into()));
        assert!(store.mark_left(&id, LeftHow::Fetched).is_ok());
    }
}
