//! The store on jj's git backend.
//!
//! ```text
//! <store>/store.toml       format version, the oldest format a reader must understand, backend, object format
//! <store>/bridge/          bare git repository: every commit, tree and blob; never colocated, never a work tree
//! <store>/repo/            jj's stores: backend metadata (store/), operations, operation heads, index
//! <store>/provenance.log   who wrote each commit (never stored in the commit itself)
//! <store>/torn/            torn tails and stale locks set aside by recovery; never deleted
//! <store>/wc/<wc>/         working-copy state
//! ```
//!
//! Durability: every object, operation, view, metadata file and provenance record a transaction writes is flushed
//! before its operation head exists (`op_heads`). Keep refs are folded into an archive chain once there are more
//! than a bound (`keep`), so fetch stays fast. Nothing is ever pruned: the engine cannot garbage-collect, and repacking
//! keeps unreachable objects.

pub(crate) mod backend;
pub(crate) mod durable;
mod fsck;
pub(crate) mod import_check;
pub(crate) mod keep;
pub(crate) mod object_copy;
pub(crate) mod op_heads;
mod op_store;
pub(crate) mod provenance;

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

use self::backend::LoomGitBackend;
use self::durable::Pending;
pub use self::keep::{FoldReport, KeepPolicy};
use self::op_heads::{Flush, LoomOpHeadsStore};
use self::op_store::LoomOpStore;
use self::provenance::ProvenanceLog;
use super::store::{
    BackendKind, FetchSource, FsckDepth, FsckReport, GitId, GitObjectSource, ImportRef, ImportReport, LeftHow,
    RecordStream, Shared, Store, StoreCursor,
};
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;
use crate::git_cmd;

/// Directory of jj's stores inside a store.
pub(crate) const REPO_DIR: &str = "repo";
/// The bare git repository.
pub(crate) const BRIDGE_DIR: &str = "bridge";
pub(crate) const TORN_DIR: &str = "torn";
const LAYOUT_FILE: &str = "store.toml";
/// The store format this build writes and reads.
pub(crate) const FORMAT: u32 = 1;
/// Locks older than this were left by a process that died; live git commands hold ref locks for milliseconds.
const STALE_LOCK_SECS: u64 = 600;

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

/// Writes `store.toml`. A store without it is not opened.
pub(crate) fn write_layout(root: &Path, backend: &str) -> Result<()> {
    let text =
        format!("format = {FORMAT}\nmin_readers = {FORMAT}\nbackend = \"{backend}\"\nobject_format = \"sha1\"\n");
    durable::write_atomic(&root.join(LAYOUT_FILE), text.as_bytes())
}

/// Refuses a store this build cannot read: no `store.toml`, or one that needs a newer reader.
pub(crate) fn check_layout(root: &Path) -> Result<()> {
    let path = root.join(LAYOUT_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Refused(format!("{} is not a loom-vcs store: it has no {LAYOUT_FILE}", root.display())));
        }
        Err(e) => return Err(Error::io(path.display())(e)),
    };
    let field = |key: &str| {
        text.lines()
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim() == key)
            .and_then(|(_, v)| v.trim().parse::<u32>().ok())
            .ok_or_else(|| Error::Refused(format!("{} has no readable {key}", path.display())))
    };
    let (format, min_readers) = (field("format")?, field("min_readers")?);
    // A newer format may still be readable by this build, but writing would record operations in a format this
    // build does not know; until a read-only open exists, it is refused.
    if format > FORMAT {
        return Err(Error::Refused(format!(
            "{} is in store format {format}; this build writes format {FORMAT} and cannot change it safely",
            root.display()
        )));
    }
    if min_readers > FORMAT {
        return Err(Error::Refused(format!(
            "{} needs loom-vcs that reads store format {min_readers}; this build reads format {FORMAT}",
            root.display()
        )));
    }
    Ok(())
}

/// Creates jj's stores under `<root>/repo` around a commit backend: the operation store, the operation heads, the
/// index, the workspace store and the submodule store.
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
    pub(crate) op_store: Arc<dyn OpStore>,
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
    /// With `durability`, operation and view files are tracked for flushing and publishing flushes before it adds
    /// the new head.
    pub(crate) fn load(
        root: &Path,
        root_commit_id: &CommitId,
        durability: Option<(Arc<Pending>, Arc<dyn Flush>)>,
    ) -> Result<Self> {
        let repo_dir = root.join(REPO_DIR);
        let op_dir = repo_dir.join("op_store");
        let root_data = RootOperationData { root_commit_id: root_commit_id.clone() };
        let simple = SimpleOpStore::load(&op_dir, root_data);
        let (op_store, flush): (Arc<dyn OpStore>, _) = match durability {
            Some((pending, flush)) => (Arc::new(LoomOpStore::new(simple, &op_dir, pending)), Some(flush)),
            None => (Arc::new(simple), None),
        };
        Ok(Self {
            op_store,
            op_heads: Arc::new(LoomOpHeadsStore::load(&repo_dir.join("op_heads"), flush)),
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

/// Everything a transaction leaves to flush: its tracked writes, jj's backend metadata table, and one barrier.
#[derive(Debug)]
struct Durability {
    root: PathBuf,
    pending: Arc<Pending>,
    extras: PathBuf,
    /// Metadata table files already durable. Files that existed when the store was opened were flushed by the
    /// process that published the operation using them.
    known_extras: Mutex<HashSet<OsString>>,
}

impl Durability {
    fn new(root: &Path, pending: Arc<Pending>) -> Self {
        let extras = root.join(REPO_DIR).join("store").join("extra");
        let known = std::fs::read_dir(&extras)
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name()).collect())
            .unwrap_or_default();
        Self { root: root.to_path_buf(), pending, extras, known_extras: Mutex::new(known) }
    }

    /// jj's metadata table: its files are written with their contents flushed but not their directory entries, and
    /// a head marker whose table file was lost makes every commit unreadable.
    fn flush_extras(&self) -> Result<()> {
        let Ok(entries) = std::fs::read_dir(&self.extras) else { return Ok(()) };
        let mut known = self.known_extras.lock().unwrap_or_else(|e| e.into_inner());
        for entry in entries.filter_map(|e| e.ok()) {
            let name = entry.file_name();
            if name == "heads" || name == "lock" || known.contains(&name) {
                continue;
            }
            durable::sync_file(&entry.path())?;
            known.insert(name);
        }
        durable::sync_dir(&self.extras)?;
        let heads = self.extras.join("heads");
        if heads.is_dir() {
            durable::sync_dir(&heads)?;
        }
        Ok(())
    }
}

impl Flush for Durability {
    fn flush(&self) -> Result<()> {
        self.pending.flush()?;
        self.flush_extras()?;
        durable::barrier(&self.root)
    }
}

/// Sets aside head markers of jj's metadata table whose table file is missing (lost by a power cut on a store
/// written before its directory entries were flushed, or damaged by hand). jj then rebuilds each commit's entry from
/// the commit itself: the change id is a commit header and the predecessors are in the operation log.
fn set_aside_dangling_extras_heads(root: &Path) -> Result<Vec<String>> {
    let extras = root.join(REPO_DIR).join("store").join("extra");
    let Ok(heads) = std::fs::read_dir(extras.join("heads")) else { return Ok(vec![]) };
    let mut moved = vec![];
    for head in heads.filter_map(|e| e.ok()) {
        let name = head.file_name();
        if table_chain_intact(&extras, &name.to_string_lossy()) {
            continue;
        }
        let dest_dir = root.join(TORN_DIR).join("extra-heads");
        std::fs::create_dir_all(&dest_dir).map_err(Error::io(dest_dir.display()))?;
        std::fs::rename(head.path(), dest_dir.join(&name)).map_err(Error::io(head.path().display()))?;
        moved.push(name.to_string_lossy().into_owned());
    }
    Ok(moved)
}

/// Whether a metadata table file and every parent file it names exist and hold at least their headers. A power cut
/// can keep a newer table file while losing an older one in its chain, and jj then cannot load any of them.
fn table_chain_intact(extras: &Path, head: &str) -> bool {
    let mut name = head.to_string();
    // A chain never repeats a file; the bound stops a damaged chain that loops.
    for _ in 0..100_000 {
        let Ok(bytes) = std::fs::read(extras.join(&name)) else { return false };
        let read_u32 = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
        let Some(parent_len) = read_u32(0) else { return false };
        let Some(parent) = bytes.get(4..4 + parent_len) else { return false };
        if read_u32(4 + parent_len).is_none() {
            return false;
        }
        if parent_len == 0 {
            return true;
        }
        let Ok(parent) = std::str::from_utf8(parent) else { return false };
        name = parent.to_string();
    }
    false
}

/// What recovery found and set aside.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Bytes of a torn provenance record copied into `torn/`.
    pub torn_provenance_bytes: usize,
    /// Lock files left by dead processes, moved into `torn/locks/`.
    pub stale_locks: Vec<String>,
    /// Keep refs folded into the archive chain because the store was past its bound.
    pub folded: usize,
}

#[derive(Debug)]
pub(crate) struct GitStore {
    root: PathBuf,
    git_dir: PathBuf,
    settings: UserSettings,
    backend: Arc<LoomGitBackend>,
    stores: JjStores,
    provenance: Arc<ProvenanceLog>,
    /// Writes outside jj's own (imported packs, refs the store sets) waiting for the next operation's flush.
    pending: Arc<Pending>,
    keep_policy: KeepPolicy,
    published: AtomicU64,
    maintenance_error: Mutex<Option<String>>,
}

impl GitStore {
    /// Creates a store in `root`, which must not exist yet.
    pub(crate) fn init(root: &Path, settings: &UserSettings) -> Result<()> {
        let git_dir = root.join(BRIDGE_DIR);
        std::fs::create_dir_all(root.join(TORN_DIR)).map_err(Error::io(root.display()))?;
        gix::init_bare(&git_dir).ctx("creating the store's git repository")?;
        // Recorded relative to jj's store directory (`<root>/repo/store`), so the store opens from any working
        // directory and a copied store uses its own git repository.
        let target = Path::new("..").join("..").join(BRIDGE_DIR);
        init_jj_stores(root, settings, &|s, store_path| {
            Ok(Box::new(
                GitBackend::init_external(&git_backend_settings(s), store_path, &target)
                    .map_err(|e| BackendInitError(e))?,
            ))
        })?;
        // `store.toml` certifies the layout, so everything it certifies is durable first, the store's own entry in
        // its parent included.
        durable::sync_tree(root)?;
        durable::barrier(root)?;
        write_layout(root, "git")
    }

    pub(crate) fn open(root: &Path, settings: &UserSettings, keep_policy: KeepPolicy) -> Result<Self> {
        check_layout(root)?;
        let git_dir = root.join(BRIDGE_DIR);
        let store_path = root.join(REPO_DIR).join("store");
        check_git_target(&store_path, &git_dir)?;
        set_aside_stale_lock(root, &git_dir.join("packed-refs.lock"), clock_secs(settings))?;
        set_aside_dangling_extras_heads(root)?;
        let git = GitBackend::load(&git_backend_settings(settings), &store_path).ctx("loading the git backend")?;
        let pending = Arc::new(Pending::default());
        let provenance = Arc::new(ProvenanceLog::new(root));
        let backend = Arc::new(LoomGitBackend::new(git, &git_dir, pending.clone(), provenance.clone()));
        let flush: Arc<dyn Flush> = Arc::new(Durability::new(root, pending.clone()));
        let stores = JjStores::load(root, backend.root_commit_id(), Some((pending.clone(), flush)))?;
        Ok(Self {
            root: root.to_path_buf(),
            git_dir,
            settings: settings.clone(),
            backend,
            stores,
            provenance,
            pending,
            keep_policy,
            published: AtomicU64::new(0),
            maintenance_error: Mutex::new(None),
        })
    }

    pub(crate) fn git_backend(&self) -> &GitBackend {
        self.backend.git()
    }

    /// Recovery for the store's owner, once when it starts: a torn provenance tail and locks left by dead processes
    /// are set aside into `torn/`, never deleted.
    pub(crate) fn recover(&self) -> Result<RecoveryReport> {
        let torn = self.root.join(TORN_DIR);
        let mut report =
            RecoveryReport { torn_provenance_bytes: self.provenance.set_aside_torn_tail(&torn)?, ..Default::default() };
        let mut locks = vec![self.git_dir.join("packed-refs.lock")];
        collect_locks(&self.git_dir.join("refs"), &mut locks);
        for lock in locks {
            if set_aside_stale_lock(&self.root, &lock, clock_secs(&self.settings))? {
                report.stale_locks.push(lock.strip_prefix(&self.git_dir).unwrap_or(&lock).display().to_string());
            }
        }
        // Counted in full here, packed refs included: the periodic check after operations counts loose refs only.
        if self.keep_ref_count()? > self.keep_policy.max_keep_refs {
            report.folded = self.fold_keep_refs()?.folded;
        }
        Ok(report)
    }

    /// Records a pack file listing, to find the packs a git command is about to add.
    pub(crate) fn packs_before(&self) -> std::collections::BTreeSet<PathBuf> {
        durable::pack_files(&self.git_dir)
    }

    /// Records the packs a git command added since `before`, for the next operation's flush.
    pub(crate) fn wrote_packs(&self, before: &std::collections::BTreeSet<PathBuf>) {
        durable::track_new_packs(&self.git_dir, before, &self.pending);
    }

    /// Flushes now what is waiting for the next operation's flush, for writes that must be durable before the
    /// caller goes on, with or without an operation.
    pub(crate) fn flush_pending(&self) -> Result<()> {
        self.pending.flush()?;
        durable::barrier(&self.git_dir)
    }

    /// Records a ref the store set (its loose file, or `packed-refs`), with every directory up to `refs`, for the
    /// next operation's flush.
    pub(crate) fn wrote_ref(&self, name: &str) {
        let loose = self.git_dir.join(name);
        if loose.is_file() {
            self.pending.file_in_tree(loose, &self.git_dir.join("refs"));
        } else {
            self.pending.file(self.git_dir.join("packed-refs"));
        }
    }

    /// The archive-commit time: the store's clock, which tests fix.
    fn now(&self) -> (i64, i32) {
        let ts = self.settings.signature().timestamp;
        (ts.timestamp.0.div_euclid(1000), ts.tz_offset)
    }

    /// Folds every keep ref into the archive chain now.
    pub(crate) fn fold_keep_refs(&self) -> Result<FoldReport> {
        keep::fold(&self.git_dir, self.now())
    }

    pub(crate) fn keep_ref_count(&self) -> Result<usize> {
        Ok(keep::keep_refs(&self.git_dir)?.len())
    }

    /// Runs after each published operation. Folding never fails the operation that triggered it: an error is kept
    /// for `maintenance_error` and the next check tries again.
    pub(crate) fn after_publish(&self) {
        let n = self.published.fetch_add(1, Ordering::Relaxed) + 1;
        // The first operation of each process checks too, so short-lived callers cannot keep a store past the bound.
        if n != 1 && !n.is_multiple_of(self.keep_policy.check_every.max(1)) {
            return;
        }
        if keep::loose_keep_ref_count(&self.git_dir) <= self.keep_policy.max_keep_refs {
            return;
        }
        let result = self.fold_keep_refs();
        *self.maintenance_error.lock().unwrap_or_else(|e| e.into_inner()) = result.err().map(|e| e.to_string());
    }

    pub(crate) fn maintenance_error(&self) -> Option<String> {
        self.maintenance_error.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Folds keep refs past the bound and packs loose objects, keeping every unreachable object.
    pub(crate) fn maintain(&self) -> Result<FoldReport> {
        let report = if self.keep_ref_count()? > self.keep_policy.max_keep_refs {
            self.fold_keep_refs()?
        } else {
            FoldReport::default()
        };
        // Packs reachable loose objects into a new pack. The loose copies are removed only once the new pack and its
        // index are durable, so a power cut can never lose both copies; unreachable loose objects stay as they are.
        let before = self.packs_before();
        git_cmd::run(&self.git_dir, ["repack", "-q"])?;
        let packed = Pending::default();
        durable::track_new_packs(&self.git_dir, &before, &packed);
        packed.flush()?;
        durable::barrier(&self.git_dir)?;
        kill_point("maintain.packed");
        git_cmd::run(&self.git_dir, ["prune-packed", "-q"])?;
        kill_point("maintain.pruned");
        Ok(report)
    }
}

/// The store's clock in seconds since the epoch (fixed in tests, so nothing reads the wall clock there).
fn clock_secs(settings: &UserSettings) -> i64 {
    settings.signature().timestamp.timestamp.0.div_euclid(1000)
}

/// Refuses a store whose engine would follow its git path somewhere other than the store's own bridge: a copied
/// store recorded with an absolute path, or a path redirected by hand, perhaps into a clone's `.git`.
fn check_git_target(store_path: &Path, git_dir: &Path) -> Result<()> {
    let target_file = store_path.join("git_target");
    let target = std::fs::read(&target_file).map_err(Error::io(target_file.display()))?;
    let target = std::str::from_utf8(&target)
        .map_err(|_| Error::Refused(format!("{} is not a UTF-8 path", target_file.display())))?;
    let resolved = store_path.join(target).canonicalize().map_err(Error::io(target))?;
    let own = git_dir.canonicalize().map_err(Error::io(git_dir.display()))?;
    if resolved != own {
        return Err(Error::Refused(format!(
            "this store's engine points at {}, not at its own git repository {}",
            resolved.display(),
            own.display()
        )));
    }
    Ok(())
}

fn collect_locks(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        match entry.file_type() {
            Ok(t) if t.is_dir() => collect_locks(&path, out),
            Ok(_) if path.extension().is_some_and(|e| e == "lock") => out.push(path),
            _ => {}
        }
    }
}

/// Moves a lock file that a dead process left behind into `torn/locks/`. A lock younger than `STALE_LOCK_SECS` may
/// belong to a live process and is left alone.
fn set_aside_stale_lock(root: &Path, lock: &Path, now_secs: i64) -> Result<bool> {
    let Ok(meta) = std::fs::symlink_metadata(lock) else { return Ok(false) };
    let modified = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok());
    let age = modified.map(|m| now_secs - i64::try_from(m.as_secs()).unwrap_or(i64::MAX));
    if !age.is_some_and(|a| a >= STALE_LOCK_SECS as i64) {
        return Ok(false);
    }
    let dest_dir = root.join(TORN_DIR).join("locks");
    std::fs::create_dir_all(&dest_dir).map_err(Error::io(dest_dir.display()))?;
    let name = lock.strip_prefix(root).unwrap_or(lock).to_string_lossy().replace('/', "%");
    let mut dest = dest_dir.join(&name);
    let mut n = 1;
    while dest.exists() {
        dest = dest_dir.join(format!("{name}.{n}"));
        n += 1;
    }
    std::fs::rename(lock, &dest).map_err(Error::io(lock.display()))?;
    Ok(true)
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
            // through gix: git itself never runs on the clone. Nothing reaches the engine before its trees are
            // checked; until then no ref names the copied objects.
            let before = self.packs_before();
            object_copy::copy_reachable(&repo, &self.git_dir, tip, &[])?;
            self.wrote_packs(&before);
            let tip_hex = tip.to_string();
            if let Some(problem) = import_check::check_new_trees(&self.git_dir, &tip_hex)? {
                // One ref per refused commit, so a later refusal never leaves an earlier one unreachable.
                let refused = format!("refs/loom/refused/{}/{tip_hex}", import.store_ref.trim_start_matches("refs/"));
                git_cmd::run(&self.git_dir, ["update-ref", refused.as_str(), &tip_hex])?;
                self.wrote_ref(&refused);
                self.flush_pending()?;
                return Err(Error::Refused(format!(
                    "{} (commit {tip_hex}) cannot be imported: {problem}. Its objects are kept in the store under {refused}",
                    import.source_ref
                )));
            }
            git_cmd::run(&self.git_dir, ["update-ref", import.store_ref.as_str(), &tip_hex])?;
            self.wrote_ref(&import.store_ref);
            report.refs.push((import.clone(), CommitId::from_bytes(tip.as_bytes())));
        }
        kill_point("import.fetched");
        let ids: Vec<&CommitId> = report.refs.iter().map(|(_, id)| id).collect();
        self.backend.git().import_head_commits(ids).ctx("recording the imported commits")?;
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

    fn provenance(&self, commit: &CommitId) -> Result<BTreeMap<String, String>> {
        Ok(self.provenance.get(commit.as_bytes())?.unwrap_or_default())
    }

    fn records_since(&self, _cursor: &StoreCursor) -> Result<RecordStream> {
        Err(unavailable("sync records"))
    }

    fn apply_records(&self, _records: RecordStream) -> Result<StoreCursor> {
        Err(unavailable("sync records"))
    }

    fn fsck(&self, depth: FsckDepth) -> Result<FsckReport> {
        fsck::fsck(self, depth)
    }
}

#[cfg(test)]
mod tests {
    use jj_lib::backend::{
        ChangeId, Commit, CopyId, MillisSinceEpoch, SecureSig, Signature, Timestamp, Tree, TreeValue,
    };
    use jj_lib::merge::Merge;
    use jj_lib::repo_path::{RepoPath, RepoPathComponentBuf};

    use super::*;
    use crate::engine::model::settings::user_settings;
    use crate::engine::op_context::{self, OperationContext};
    use crate::engine::{Identity, StoreOptions};

    fn store() -> (tempfile::TempDir, GitStore) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let opts = StoreOptions {
            identity: Identity { name: "T".into(), email: "t@example.com".into() },
            fixed_time: Some("2026-01-02T03:04:05Z".into()),
            id_seed: Some(1),
            keep: KeepPolicy::default(),
            signer: None,
        };
        let settings = user_settings(&opts).unwrap();
        GitStore::init(&root, &settings).unwrap();
        let store = GitStore::open(&root, &settings, KeepPolicy::default()).unwrap();
        (dir, store)
    }

    fn context() -> op_context::ContextGuard {
        op_context::enter(OperationContext { attributes: [("actor".to_string(), "test".to_string())].into() })
    }

    fn person(name: &str, millis: i64, tz: i32) -> Signature {
        Signature {
            name: name.into(),
            email: format!("{name}@example.com"),
            timestamp: Timestamp { timestamp: MillisSinceEpoch(millis), tz_offset: tz },
        }
    }

    fn tree_with(store: &GitStore, name: &str, content: &[u8]) -> jj_lib::backend::TreeId {
        let path = RepoPath::root();
        let file = block_on(store.backend.write_file(path, &mut futures::io::Cursor::new(content.to_vec()))).unwrap();
        let entry = TreeValue::File { id: file, executable: false, copy_id: CopyId::placeholder() };
        let tree = Tree::from_sorted_entries(vec![(RepoPathComponentBuf::new(name).unwrap(), entry)]);
        block_on(store.backend.write_tree(path, &tree)).unwrap()
    }

    fn commit_on(parent: CommitId, tree: jj_lib::backend::TreeId, change: u8) -> Commit {
        Commit {
            parents: vec![parent],
            predecessors: vec![],
            root_tree: Merge::resolved(tree),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::new(vec![change; 16]),
            description: "plain\n".into(),
            author: person("a", 1_700_000_000_000, 60),
            committer: person("c", 1_700_000_100_000, -300),
            secure_sig: None,
        }
    }

    #[test]
    fn a_commit_with_every_field_populated_round_trips_through_the_backend() {
        let (_dir, store) = store();
        let _context = context();
        let root = store.backend.root_commit_id().clone();
        let base_tree = tree_with(&store, "f", b"base\n");
        let (base, _) = block_on(store.backend.write_commit(commit_on(root, base_tree.clone(), 1), None)).unwrap();
        let (left, right) = (tree_with(&store, "f", b"left\n"), tree_with(&store, "f", b"right\n"));
        let full = Commit {
            parents: vec![base.clone()],
            predecessors: vec![base.clone()],
            root_tree: Merge::from_vec(vec![left, base_tree, right]),
            conflict_labels: Merge::from_vec(vec!["left".to_string(), "base".to_string(), "right".to_string()]),
            change_id: ChangeId::new(vec![7; 16]),
            description: "every field\n\nwith a body\n".into(),
            author: person("author", 1_700_000_200_000, 330),
            committer: person("committer", 1_700_000_300_000, -480),
            secure_sig: None,
        };
        // Armored like gpg and ssh output, ending in a newline: git's header encoding adds one on read otherwise.
        const SIG: &[u8] = b"-----BEGIN SSH SIGNATURE-----\ntest\n-----END SSH SIGNATURE-----\n";
        let mut signed_data = None;
        let mut sign = |data: &[u8]| {
            signed_data = Some(data.to_vec());
            Ok(SIG.to_vec())
        };
        let (id, written) = block_on(store.backend.write_commit(full.clone(), Some(&mut sign))).unwrap();
        let read = block_on(store.backend.read_commit(&id)).unwrap();
        assert_eq!(read, written, "what was written reads back unchanged");
        let mut want = full;
        want.secure_sig = Some(SecureSig { data: signed_data.expect("the commit was signed"), sig: SIG.to_vec() });
        assert_eq!(read, want, "every field survives, the signature included");
    }

    #[test]
    fn a_commit_written_outside_an_operation_context_is_refused() {
        let (_dir, store) = store();
        let root = store.backend.root_commit_id().clone();
        let tree = tree_with(&store, "f", b"x\n");
        let err = block_on(store.backend.write_commit(commit_on(root.clone(), tree.clone(), 2), None));
        assert!(err.is_err(), "no context, no commit");
        let _context = context();
        let (id, _) = block_on(store.backend.write_commit(commit_on(root, tree, 2), None)).unwrap();
        assert_eq!(store.provenance(&id).unwrap().get("actor").map(String::as_str), Some("test"));
    }

    #[test]
    fn the_engine_can_never_garbage_collect_the_store() {
        let (_dir, store) = store();
        let epoch = std::time::SystemTime::UNIX_EPOCH;
        assert!(block_on(store.backend().gc(&[], epoch)).is_err(), "through the handle jj gets");
        assert!(block_on(store.backend.gc(&[], epoch)).is_err(), "on the store's own backend");
        assert!(block_on(store.stores.op_store.gc(&[], epoch)).is_err(), "operations too");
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

    #[test]
    fn a_store_needing_a_newer_reader_or_without_a_layout_file_is_refused() {
        let (dir, store) = store();
        let root = store.root().to_path_buf();
        drop(store);
        let layout = root.join(LAYOUT_FILE);
        let text = std::fs::read_to_string(&layout).unwrap();
        assert!(text.contains("format = 1\nmin_readers = 1\n"), "{text}");
        std::fs::write(&layout, text.replace("min_readers = 1", "min_readers = 2")).unwrap();
        let err = check_layout(&root).unwrap_err().to_string();
        assert!(err.contains("format 2") && err.contains("format 1"), "{err}");
        std::fs::remove_file(&layout).unwrap();
        assert!(check_layout(&root).unwrap_err().to_string().contains("not a loom-vcs store"));
        drop(dir);
    }

    #[test]
    fn a_store_in_a_newer_format_is_not_opened_for_writing_even_if_this_build_could_read_it() {
        let (_dir, store) = store();
        let root = store.root().to_path_buf();
        drop(store);
        let layout = root.join(LAYOUT_FILE);
        let text = std::fs::read_to_string(&layout).unwrap();
        std::fs::write(&layout, text.replace("format = 1\n", "format = 2\n")).unwrap();
        let err = check_layout(&root).unwrap_err().to_string();
        assert!(err.contains("store format 2") && err.contains("cannot change it safely"), "{err}");
    }
}
