//! loom vcs's native object store: jj's `Backend` over one SQLite database per store.
//!
//! Objects are content-addressed (BLAKE2b-512, the same hashing as jj's own simple store) and kept in one database
//! in WAL mode, so a store is a single file plus its log: no loose objects, no keep-refs, and transactions that are
//! atomic for many writing processes. Git is a bridge at the edges (`bridge`): import from a git repository is
//! lossless, and the same commit always exports to the same git commit id.

pub(crate) mod bridge;
pub(crate) mod codec;

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Mutex;
use std::time::SystemTime;

use async_trait::async_trait;
use blake2::{Blake2b512, Digest as _};
use futures::stream::BoxStream;
use futures::{AsyncRead, AsyncReadExt as _, StreamExt as _};
use jj_lib::backend::{
    Backend, BackendError, BackendInitError, BackendLoadError, BackendResult, ChangeId, Commit, CommitId, CopyHistory,
    CopyId, CopyRecord, FileId, MillisSinceEpoch, RelatedCopy, SigningFn, SymlinkId, Tree, TreeId, make_root_commit,
};
use jj_lib::content_hash::blake2b_hash;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use rusqlite::{Connection, OptionalExtension as _, params};

use self::codec::{StoredCommit, StoredTree};

const COMMIT_ID_LENGTH: usize = 64;
const CHANGE_ID_LENGTH: usize = 16;
const DB_FILE: &str = "objects.db";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub(crate) enum Kind {
    File = 1,
    Symlink = 2,
    Tree = 3,
    Commit = 4,
}

pub(crate) struct NativeBackend {
    path: PathBuf,
    db: Mutex<Connection>,
    root_commit_id: CommitId,
    root_change_id: ChangeId,
    empty_tree_id: TreeId,
}

impl std::fmt::Debug for NativeBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeBackend").field("path", &self.path).finish_non_exhaustive()
    }
}

fn other(err: impl std::fmt::Display) -> BackendError {
    BackendError::Other(err.to_string().into())
}

fn open_db(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open(path.join(DB_FILE))?;
    db.busy_timeout(std::time::Duration::from_secs(60))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    // A killed process never loses a committed transaction in WAL mode. NORMAL defers the fsync to checkpoints,
    // which `sync` forces before an operation that references these objects is published.
    db.pragma_update(None, "synchronous", "NORMAL")?;
    db.pragma_update(None, "checkpoint_fullfsync", "ON")?;
    // The log is reused after each checkpoint; without a limit it keeps the size of the largest import forever.
    db.pragma_update(None, "journal_size_limit", 64 * 1024 * 1024)?;
    Ok(db)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS object (
  kind INTEGER NOT NULL,
  id   BLOB NOT NULL,
  -- 1 when `data` is zlib-compressed; ids are always of the uncompressed bytes.
  zlib INTEGER NOT NULL DEFAULT 0,
  data BLOB NOT NULL,
  PRIMARY KEY (kind, id)
) WITHOUT ROWID;
-- One row per object exported to or imported from git: the native id and the git id it is equal to.
CREATE TABLE IF NOT EXISTS git_map (
  kind   INTEGER NOT NULL,
  native BLOB NOT NULL,
  git    BLOB NOT NULL,
  PRIMARY KEY (kind, native)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS git_map_by_git ON git_map (kind, git);
";

impl NativeBackend {
    pub(crate) const NAME: &'static str = "loom-native";

    pub(crate) fn init(store_path: &Path) -> Result<Self, BackendInitError> {
        let backend = Self::open(store_path).map_err(|e| BackendInitError(e.into()))?;
        let empty = StoredTree { tree: Tree::default(), git_raw: None };
        backend
            .put(Kind::Tree, backend.empty_tree_id.as_bytes(), &codec::encode_tree(&empty))
            .map_err(|e| BackendInitError(e.into()))?;
        Ok(backend)
    }

    pub(crate) fn load(store_path: &Path) -> Result<Self, BackendLoadError> {
        Self::open(store_path).map_err(|e| BackendLoadError(e.into()))
    }

    fn open(store_path: &Path) -> rusqlite::Result<Self> {
        let db = open_db(store_path)?;
        db.execute_batch(SCHEMA)?;
        Ok(Self {
            path: store_path.to_path_buf(),
            db: Mutex::new(db),
            root_commit_id: CommitId::from_bytes(&[0; COMMIT_ID_LENGTH]),
            root_change_id: ChangeId::from_bytes(&[0; CHANGE_ID_LENGTH]),
            empty_tree_id: TreeId::new(blake2b_hash(&Tree::default()).to_vec()),
        })
    }

    fn with_db<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> BackendResult<T> {
        let db = self.db.lock().map_err(|_| other("the object database lock is poisoned"))?;
        f(&db).map_err(other)
    }

    fn put(&self, kind: Kind, id: &[u8], data: &[u8]) -> BackendResult<()> {
        let compressed = compress(data);
        let (zlib, stored) = match &compressed {
            Some(c) => (1, c.as_slice()),
            None => (0, data),
        };
        self.with_db(|db| {
            db.prepare_cached("INSERT OR IGNORE INTO object (kind, id, zlib, data) VALUES (?1, ?2, ?3, ?4)")?
                .execute(params![kind as u8, id, zlib, stored])
                .map(|_| ())
        })
    }

    pub(crate) fn get(&self, kind: Kind, id: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        let row: Option<(i64, Vec<u8>)> = self.with_db(|db| {
            db.prepare_cached("SELECT zlib, data FROM object WHERE kind = ?1 AND id = ?2")?
                .query_row(params![kind as u8, id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()
        })?;
        match row {
            None => Ok(None),
            Some((0, data)) => Ok(Some(data)),
            Some((_, data)) => decompress(&data).map(Some),
        }
    }

    fn get_required(&self, kind: Kind, id: &[u8], hash: impl FnOnce() -> String) -> BackendResult<Vec<u8>> {
        self.get(kind, id)?.ok_or_else(|| BackendError::ObjectNotFound {
            object_type: format!("{kind:?}").to_lowercase(),
            hash: hash(),
            source: Some("not in the native store".into()),
        })
    }

    /// Makes every object written so far durable on disk. Called before an operation that refers to them is
    /// published, so a power cut cannot leave a published operation pointing at lost objects.
    pub(crate) fn sync(&self) -> BackendResult<()> {
        self.with_db(|db| db.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(())))
    }

    pub(crate) fn object_count(&self) -> BackendResult<i64> {
        self.with_db(|db| db.query_row("SELECT count(*) FROM object", [], |row| row.get(0)))
    }

    pub(crate) fn write_file_bytes(&self, data: &[u8]) -> BackendResult<FileId> {
        let id = Blake2b512::digest(data);
        self.put(Kind::File, &id, data)?;
        Ok(FileId::new(id.to_vec()))
    }

    pub(crate) fn read_file_bytes(&self, id: &FileId) -> BackendResult<Vec<u8>> {
        self.get_required(Kind::File, id.as_bytes(), || id.hex())
    }

    pub(crate) fn write_stored_tree(&self, stored: &StoredTree) -> BackendResult<TreeId> {
        let id = match &stored.git_raw {
            None => blake2b_hash(&stored.tree).to_vec(),
            Some(raw) => hash_with_git_raw(b"tree", &blake2b_hash(&stored.tree), raw),
        };
        self.put(Kind::Tree, &id, &codec::encode_tree(stored))?;
        Ok(TreeId::new(id))
    }

    pub(crate) fn read_stored_tree(&self, id: &TreeId) -> BackendResult<StoredTree> {
        let data = self.get_required(Kind::Tree, id.as_bytes(), || id.hex())?;
        codec::decode_tree(&data).map_err(other)
    }

    pub(crate) fn write_stored_commit(&self, stored: &StoredCommit) -> BackendResult<CommitId> {
        let id = match &stored.git_raw {
            None => blake2b_hash(&stored.commit).to_vec(),
            Some(raw) => hash_with_git_raw(b"commit", &blake2b_hash(&stored.commit), raw),
        };
        self.put(Kind::Commit, &id, &codec::encode_commit(stored))?;
        Ok(CommitId::new(id))
    }

    pub(crate) fn read_stored_commit(&self, id: &CommitId) -> BackendResult<StoredCommit> {
        let data = self.get_required(Kind::Commit, id.as_bytes(), || id.hex())?;
        codec::decode_commit(&data).map_err(other)
    }

    pub(crate) fn git_id(&self, kind: Kind, native: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        self.with_db(|db| {
            db.prepare_cached("SELECT git FROM git_map WHERE kind = ?1 AND native = ?2")?
                .query_row(params![kind as u8, native], |row| row.get(0))
                .optional()
        })
    }

    pub(crate) fn native_id(&self, kind: Kind, git: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        self.with_db(|db| {
            db.prepare_cached("SELECT native FROM git_map WHERE kind = ?1 AND git = ?2 LIMIT 1")?
                .query_row(params![kind as u8, git], |row| row.get(0))
                .optional()
        })
    }

    pub(crate) fn map_git(&self, kind: Kind, native: &[u8], git: &[u8]) -> BackendResult<()> {
        self.with_db(|db| {
            db.prepare_cached("INSERT OR IGNORE INTO git_map (kind, native, git) VALUES (?1, ?2, ?3)")?
                .execute(params![kind as u8, native, git])
                .map(|_| ())
        })
    }

    /// Runs `f` in one database transaction, so a large import commits once instead of once per object.
    pub(crate) fn batch<T>(&self, f: impl FnOnce() -> BackendResult<T>) -> BackendResult<T> {
        self.with_db(|db| db.execute_batch("BEGIN IMMEDIATE"))?;
        match f() {
            Ok(v) => {
                self.with_db(|db| db.execute_batch("COMMIT"))?;
                self.with_db(|db| db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())))?;
                Ok(v)
            }
            Err(e) => {
                let _rollback = self.with_db(|db| db.execute_batch("ROLLBACK"));
                Err(e)
            }
        }
    }
}

/// Objects below this size are stored as they are: compression would not pay for itself.
const COMPRESS_MIN: usize = 256;

fn compress(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    if data.len() < COMPRESS_MIN {
        return None;
    }
    let mut enc = flate2::write::ZlibEncoder::new(Vec::with_capacity(data.len() / 2), flate2::Compression::fast());
    enc.write_all(data).ok()?;
    let out = enc.finish().ok()?;
    (out.len() < data.len()).then_some(out)
}

fn decompress(data: &[u8]) -> BackendResult<Vec<u8>> {
    use std::io::Read as _;
    let mut out = Vec::with_capacity(data.len() * 3);
    flate2::read::ZlibDecoder::new(data).read_to_end(&mut out).map_err(other)?;
    Ok(out)
}

fn hash_with_git_raw(kind: &[u8], engine_hash: &[u8], raw: &[u8]) -> Vec<u8> {
    let mut h = Blake2b512::new();
    h.update(b"loom-git-raw ");
    h.update(kind);
    h.update([0]);
    h.update(engine_hash);
    h.update(raw);
    h.finalize().to_vec()
}

/// Git keeps whole seconds; the native store keeps the same, so a commit imported from git and the commit it was
/// exported from are one and the same object.
fn truncate_to_seconds(t: &mut MillisSinceEpoch) {
    t.0 = t.0.div_euclid(1000) * 1000;
}

#[async_trait]
impl Backend for NativeBackend {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn commit_id_length(&self) -> usize {
        COMMIT_ID_LENGTH
    }

    fn change_id_length(&self) -> usize {
        CHANGE_ID_LENGTH
    }

    fn root_commit_id(&self) -> &CommitId {
        &self.root_commit_id
    }

    fn root_change_id(&self) -> &ChangeId {
        &self.root_change_id
    }

    fn empty_tree_id(&self) -> &TreeId {
        &self.empty_tree_id
    }

    fn concurrency(&self) -> usize {
        1
    }

    async fn read_file(&self, _path: &RepoPath, id: &FileId) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        Ok(Box::pin(futures::io::Cursor::new(self.read_file_bytes(id)?)))
    }

    async fn write_file(
        &self,
        _path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        let mut data = vec![];
        contents.read_to_end(&mut data).await.map_err(other)?;
        self.write_file_bytes(&data)
    }

    async fn read_symlink(&self, _path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        let data = self.get_required(Kind::Symlink, id.as_bytes(), || id.hex())?;
        String::from_utf8(data).map_err(other)
    }

    async fn write_symlink(&self, _path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        let id = Blake2b512::digest(target.as_bytes());
        self.put(Kind::Symlink, &id, target.as_bytes())?;
        Ok(SymlinkId::new(id.to_vec()))
    }

    async fn read_copy(&self, _id: &CopyId) -> BackendResult<CopyHistory> {
        Err(BackendError::Unsupported("the native store does not track copies yet".into()))
    }

    async fn write_copy(&self, _copy: &CopyHistory) -> BackendResult<CopyId> {
        Err(BackendError::Unsupported("the native store does not track copies yet".into()))
    }

    async fn get_related_copies(&self, _copy_id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        Err(BackendError::Unsupported("the native store does not track copies yet".into()))
    }

    async fn read_tree(&self, _path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        Ok(self.read_stored_tree(id)?.tree)
    }

    async fn write_tree(&self, _path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        self.write_stored_tree(&StoredTree { tree: contents.clone(), git_raw: None })
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        if *id == self.root_commit_id {
            return Ok(make_root_commit(self.root_change_id.clone(), self.empty_tree_id.clone()));
        }
        Ok(self.read_stored_commit(id)?.commit)
    }

    async fn write_commit(
        &self,
        mut contents: Commit,
        _sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        if contents.parents.is_empty() {
            return Err(other("cannot write a commit with no parents"));
        }
        truncate_to_seconds(&mut contents.author.timestamp.timestamp);
        truncate_to_seconds(&mut contents.committer.timestamp.timestamp);
        contents.secure_sig = None;
        // Rewrite history lives in the operation log; the commit's own copy is deprecated in jj and would make the
        // id depend on data the store does not keep.
        contents.predecessors.clear();
        let id = self.write_stored_commit(&StoredCommit { commit: contents.clone(), git_raw: None })?;
        Ok((id, contents))
    }

    fn get_copy_records(
        &self,
        _paths: Option<&[RepoPathBuf]>,
        _root: &CommitId,
        _head: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        Ok(futures::stream::empty().boxed())
    }

    async fn gc(&self, _heads: &[CommitId], _keep_newer: SystemTime) -> BackendResult<()> {
        // Nothing is ever deleted automatically; removing objects is an explicit owner command.
        Ok(())
    }
}

/// The native store behind the store contract. Frozen: kept only until the git-backend store's fetch passes its gate.
#[derive(Debug)]
pub(crate) struct NativeStore {
    root: PathBuf,
    git_dir: PathBuf,
    backend: std::sync::Arc<NativeBackend>,
    stores: crate::engine::store_git::JjStores,
}

impl NativeStore {
    pub(crate) fn init(root: &Path, settings: &jj_lib::settings::UserSettings) -> crate::Result<()> {
        use crate::error::EngineContext as _;
        std::fs::create_dir_all(root).map_err(crate::Error::io(root.display()))?;
        gix::init_bare(root.join(crate::engine::store_git::BRIDGE_DIR)).ctx("creating the store's git repository")?;
        crate::engine::store_git::init_jj_stores(root, settings, &|_, path| Ok(Box::new(NativeBackend::init(path)?)))?;
        crate::engine::store_git::write_layout(root, NativeBackend::NAME)
    }

    pub(crate) fn open(root: &Path) -> crate::Result<Self> {
        use crate::error::EngineContext as _;
        crate::engine::store_git::check_layout(root)?;
        let path = root.join(crate::engine::store_git::REPO_DIR).join("store");
        let backend = std::sync::Arc::new(NativeBackend::load(&path).ctx("loading the native store")?);
        let stores = crate::engine::store_git::JjStores::load(root, backend.root_commit_id(), None)?;
        Ok(Self { root: root.to_path_buf(), git_dir: root.join(crate::engine::store_git::BRIDGE_DIR), backend, stores })
    }

    pub(crate) fn native(&self) -> &NativeBackend {
        &self.backend
    }

    /// Exports into any git repository; into the store's own one, the export is recorded in the git map.
    pub(crate) fn export_to(&self, id: &CommitId, git_dir: &Path) -> crate::Result<String> {
        use crate::error::EngineContext as _;
        let target = crate::engine::bridge::open_git_readonly(git_dir)?;
        let native = self.native();
        if git_dir != self.git_dir {
            let git = bridge::Bridge::fresh(native, &target).export_commit(id).ctx("exporting to git")?;
            return Ok(git.to_string());
        }
        let git = native.batch(|| bridge::Bridge::new(native, &target).export_commit(id)).ctx("exporting to git")?;
        Ok(git.to_string())
    }

    pub(crate) fn bundle_export(&self, tip: &CommitId, have: &[CommitId], out: &Path) -> crate::Result<()> {
        use crate::error::EngineContext as _;
        let bytes = bundle::export(self.native(), std::slice::from_ref(tip), have).ctx("writing a bundle")?;
        std::fs::write(out, bytes).map_err(crate::Error::io(out.display()))
    }

    pub(crate) fn bundle_import(&self, path: &Path) -> crate::Result<Vec<CommitId>> {
        use crate::error::EngineContext as _;
        let bytes = std::fs::read(path).map_err(crate::Error::io(path.display()))?;
        bundle::import(self.native(), &bytes).ctx("reading a bundle")
    }
}

impl crate::engine::store::Store for NativeStore {
    fn kind(&self) -> crate::engine::store::BackendKind {
        crate::engine::store::BackendKind::Native
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn backend(&self) -> Box<dyn Backend> {
        Box::new(crate::engine::store::Shared(self.backend.clone()))
    }

    fn op_store(&self) -> std::sync::Arc<dyn jj_lib::op_store::OpStore> {
        self.stores.op_store.clone()
    }

    fn op_heads_store(&self) -> std::sync::Arc<dyn jj_lib::op_heads_store::OpHeadsStore> {
        self.stores.op_heads.clone()
    }

    fn index_store(&self) -> std::sync::Arc<dyn jj_lib::index_store::IndexStore> {
        self.stores.index.clone()
    }

    fn workspace_store(&self) -> std::sync::Arc<dyn jj_lib::workspace_store::WorkspaceStore> {
        self.stores.workspace.clone()
    }

    fn submodule_store(&self) -> std::sync::Arc<dyn jj_lib::submodule_store::SubmoduleStore> {
        self.stores.submodule.clone()
    }

    fn import_git(
        &self,
        source: &crate::engine::store::GitObjectSource,
        refs: &[crate::engine::store::ImportRef],
    ) -> crate::Result<crate::engine::store::ImportReport> {
        use crate::error::EngineContext as _;
        let crate::engine::store::GitObjectSource::Repository(path) = source;
        let repo = crate::engine::bridge::open_git_readonly(path)?;
        let mut report = crate::engine::store::ImportReport::default();
        for import in refs {
            let tip = repo
                .find_reference(import.source_ref.as_str())
                .ctx("finding the git ref")?
                .peel_to_commit()
                .ctx("peeling the git ref to a commit")?
                .id;
            let native = self.native();
            let id =
                native.batch(|| bridge::Bridge::new(native, &repo).import_commit(tip)).ctx("importing from git")?;
            report.refs.push((import.clone(), id));
        }
        Ok(report)
    }

    fn export_git(&self, commit: &CommitId) -> crate::Result<crate::engine::store::GitId> {
        self.export_to(commit, &self.git_dir).map(crate::engine::store::GitId)
    }

    fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    fn mark_left(&self, _commit: &CommitId, _how: crate::engine::store::LeftHow) -> crate::Result<()> {
        Err(crate::Error::Unavailable("the native store is frozen".into()))
    }

    fn ensure_present(
        &self,
        _ids: &[crate::engine::store::GitId],
        _from: &crate::engine::store::FetchSource,
    ) -> crate::Result<()> {
        Err(crate::Error::Unavailable("the native store is frozen".into()))
    }

    fn provenance(&self, _commit: &CommitId) -> crate::Result<std::collections::BTreeMap<String, String>> {
        Err(crate::Error::Unavailable("the native store is frozen".into()))
    }

    fn records_since(
        &self,
        _cursor: &crate::engine::store::StoreCursor,
    ) -> crate::Result<crate::engine::store::RecordStream> {
        Err(crate::Error::Unavailable("the native store is frozen".into()))
    }

    fn apply_records(
        &self,
        _records: crate::engine::store::RecordStream,
    ) -> crate::Result<crate::engine::store::StoreCursor> {
        Err(crate::Error::Unavailable("the native store is frozen".into()))
    }

    fn fsck(&self, _depth: crate::engine::store::FsckDepth) -> crate::Result<crate::engine::store::FsckReport> {
        Err(crate::Error::Unavailable("the native store is frozen".into()))
    }
}

/// Bundles carry native objects between stores unchanged, so a change keeps its commit ids on every device.
pub(crate) mod bundle {
    use std::collections::{HashSet, VecDeque};

    use jj_lib::backend::{BackendResult, CommitId, TreeId, TreeValue};
    use jj_lib::object_id::ObjectId as _;

    use super::{Kind, NativeBackend, codec, other};

    const MAGIC: &[u8] = b"loom-vcs native bundle 1\n";

    fn kind_from(tag: u8) -> Option<Kind> {
        [Kind::File, Kind::Symlink, Kind::Tree, Kind::Commit].into_iter().find(|k| *k as u8 == tag)
    }

    /// Every object reachable from `tips` that is not reachable from `have`.
    pub(crate) fn export(native: &NativeBackend, tips: &[CommitId], have: &[CommitId]) -> BackendResult<Vec<u8>> {
        let root = jj_lib::backend::Backend::root_commit_id(native).clone();
        let mut excluded = HashSet::new();
        let mut queue: VecDeque<CommitId> = have.iter().cloned().collect();
        while let Some(id) = queue.pop_front() {
            if id == root || !excluded.insert(id.clone()) {
                continue;
            }
            queue.extend(native.read_stored_commit(&id)?.commit.parents);
        }
        let mut out = MAGIC.to_vec();
        let mut put = |kind: Kind, id: &[u8], data: &[u8]| {
            out.push(kind as u8);
            out.extend_from_slice(&(id.len() as u32).to_le_bytes());
            out.extend_from_slice(id);
            out.extend_from_slice(&(data.len() as u64).to_le_bytes());
            out.extend_from_slice(data);
        };
        let mut seen_trees: HashSet<TreeId> = HashSet::new();
        let mut seen_blobs: HashSet<(u8, Vec<u8>)> = HashSet::new();
        let mut commits = Vec::new();
        let mut queue: VecDeque<CommitId> = tips.iter().cloned().collect();
        let mut seen_commits = HashSet::new();
        while let Some(id) = queue.pop_front() {
            if id == root || excluded.contains(&id) || !seen_commits.insert(id.clone()) {
                continue;
            }
            let stored = native.read_stored_commit(&id)?;
            queue.extend(stored.commit.parents.iter().cloned());
            commits.push((id, stored));
        }
        for (id, stored) in commits.iter().rev() {
            let mut trees: Vec<TreeId> = stored.commit.root_tree.iter().cloned().collect();
            while let Some(tree_id) = trees.pop() {
                if !seen_trees.insert(tree_id.clone()) {
                    continue;
                }
                let data = native.get(Kind::Tree, tree_id.as_bytes())?.ok_or_else(|| other("tree missing"))?;
                for entry in codec::decode_tree(&data).map_err(other)?.tree.entries() {
                    let (kind, blob) = match entry.value() {
                        TreeValue::File { id, .. } => (Kind::File, id.to_bytes()),
                        TreeValue::Symlink(id) => (Kind::Symlink, id.to_bytes()),
                        TreeValue::Tree(id) => {
                            trees.push(id.clone());
                            continue;
                        }
                        TreeValue::GitSubmodule(_) => continue,
                    };
                    if seen_blobs.insert((kind as u8, blob.clone())) {
                        let data = native.get(kind, &blob)?.ok_or_else(|| other("blob missing"))?;
                        put(kind, &blob, &data);
                    }
                }
                put(Kind::Tree, tree_id.as_bytes(), &data);
            }
            put(Kind::Commit, id.as_bytes(), &codec::encode_commit(stored));
        }
        Ok(out)
    }

    /// Checks every object's id against its bytes, then stores them. Returns the commits, oldest first.
    pub(crate) fn import(native: &NativeBackend, bytes: &[u8]) -> BackendResult<Vec<CommitId>> {
        let mut rest = bytes.strip_prefix(MAGIC).ok_or_else(|| other("not a loom vcs native bundle"))?;
        let mut take = |n: usize| -> BackendResult<&[u8]> {
            if rest.len() < n {
                return Err(other("truncated bundle"));
            }
            let (head, tail) = rest.split_at(n);
            rest = tail;
            Ok(head)
        };
        let mut commits = vec![];
        native.batch(|| {
            loop {
                let Ok(tag) = take(1) else { break };
                let kind = kind_from(tag[0]).ok_or_else(|| other("unknown object kind in bundle"))?;
                let id_len = u32::from_le_bytes(take(4)?.try_into().expect("4 bytes")) as usize;
                let id = take(id_len)?.to_vec();
                let data_len = usize::try_from(u64::from_le_bytes(take(8)?.try_into().expect("8 bytes")))
                    .map_err(|_| other("bundle object too large"))?;
                let data = take(data_len)?;
                let computed = match kind {
                    Kind::File => native.write_file_bytes(data)?.to_bytes(),
                    Kind::Symlink => {
                        let target = std::str::from_utf8(data).map_err(|_| other("symlink target is not UTF-8"))?;
                        pollster::block_on(jj_lib::backend::Backend::write_symlink(
                            native,
                            jj_lib::repo_path::RepoPath::root(),
                            target,
                        ))?
                        .to_bytes()
                    }
                    Kind::Tree => native.write_stored_tree(&codec::decode_tree(data).map_err(other)?)?.to_bytes(),
                    Kind::Commit => {
                        let id = native.write_stored_commit(&codec::decode_commit(data).map_err(other)?)?;
                        commits.push(id.clone());
                        id.to_bytes()
                    }
                };
                if computed != id {
                    return Err(other("a bundle object does not match its id; the bundle is refused"));
                }
            }
            Ok(())
        })?;
        Ok(commits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_come_back_byte_for_byte_whether_or_not_they_were_compressed() {
        let dir = tempfile::tempdir().unwrap();
        let native = NativeBackend::init(dir.path()).unwrap();
        let small = b"tiny".to_vec();
        let big = "a line that repeats\n".repeat(2_000).into_bytes();
        let random: Vec<u8> = (0..4096u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        for data in [&small, &big, &random] {
            let id = native.write_file_bytes(data).unwrap();
            assert_eq!(&native.read_file_bytes(&id).unwrap(), data);
        }
        let stored: Vec<(i64, i64)> = native
            .with_db(|db| {
                db.prepare("SELECT zlib, length(data) FROM object WHERE kind = 1 ORDER BY length(data)")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect()
            })
            .unwrap();
        assert!(stored.contains(&(0, small.len() as i64)), "small objects are stored raw: {stored:?}");
        assert!(stored.iter().any(|(z, len)| *z == 1 && (*len as usize) < big.len() / 10), "{stored:?}");
    }

    #[test]
    fn a_file_id_is_the_hash_of_its_content_so_equal_files_are_stored_once() {
        let dir = tempfile::tempdir().unwrap();
        let native = NativeBackend::init(dir.path()).unwrap();
        let a = native.write_file_bytes(b"same").unwrap();
        let b = native.write_file_bytes(b"same").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, native.write_file_bytes(b"other").unwrap());
    }
}
