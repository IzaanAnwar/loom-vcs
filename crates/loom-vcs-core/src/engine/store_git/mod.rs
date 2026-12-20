//! The store on jj's git backend.
//!
//! ```text
//! <store>/store.toml       store format, backend, object format
//! <store>/bridge/          bare git repository: every commit, tree and blob; never colocated, never a work tree
//! <store>/HEAD             the commit point: the current operation and records (`head`)
//! <store>/lock, open       the store lock and the open lock, with `open.d/`, a record per open (`locks`)
//! <store>/records/         the records' nodes (`nodes`)
//! <store>/repo/            jj's stores: backend metadata (store/), operations, index
//! <store>/provenance.log   who wrote each commit (never stored in the commit itself)
//! <store>/incoming/<n>/    what one open store wrote and has not published (`incoming`)
//! <store>/torn/            torn tails, stale locks and unpublished writes set aside; never deleted
//! <store>/wc/<wc>/         working-copy state
//! ```
//!
//! Durability: every object, operation, view, metadata file and provenance record a write makes is in the store and
//! flushed before the `HEAD` that names it is renamed in (`durable`, `head`). Keep refs are folded into an archive
//! chain once there are more than a bound (`keep`), so fetch stays fast. Nothing is ever pruned: the engine cannot
//! garbage-collect, and repacking keeps unreachable objects.

pub(crate) mod anchor;
pub(crate) mod backend;
pub(crate) mod durable;
mod fsck;
pub(crate) mod head;
pub(crate) mod import_check;
mod incoming;
pub(crate) mod keep;
pub(crate) mod locks;
pub(crate) mod nodes;
pub(crate) mod object_copy;
pub(crate) mod op_heads;
mod op_store;
pub(crate) mod provenance;
pub(crate) mod sweep;

use std::collections::{BTreeMap, BTreeSet};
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
use jj_lib::op_store::{OpStore, OperationId, RootOperationData};
use jj_lib::settings::UserSettings;
use jj_lib::signing::Signer;
use jj_lib::simple_op_store::SimpleOpStore;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use jj_lib::store_factories::StoreInitializers;
use jj_lib::submodule_store::SubmoduleStore;
use jj_lib::workspace_store::WorkspaceStore;

use self::backend::VcsGitBackend;
use self::durable::Durability;
use self::head::StoreHead;
use self::incoming::Incoming;
pub use self::keep::{FoldReport, KeepPolicy};
use self::locks::StoreLock;
use self::nodes::DiskNodes;
use self::op_heads::VcsOpHeadsStore;
use self::op_store::VcsOpStore;
use self::provenance::ProvenanceLog;
use super::store::{FsckDepth, FsckReport, Shared};
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;
use crate::git_cmd;
use crate::lanes::trie::Root;

/// Directory of jj's stores inside a store.
pub(crate) const REPO_DIR: &str = "repo";
/// The bare git repository.
pub(crate) const BRIDGE_DIR: &str = "bridge";
pub(crate) const TORN_DIR: &str = "torn";
const LAYOUT_FILE: &str = "store.toml";
/// Where jj names what an operation writes, under `repo/`: each file is flushed by jj before it is named.
const JJ_WRITES: [&str; 6] =
    ["op_store/operations", "op_store/views", "store/extra", "store/extra/heads", "index/op_links", "index/segments"];
/// The store format this build reads and writes: 3 has one commit point, `HEAD`, where 2 had jj's operation heads.
pub(crate) const FORMAT: u32 = 3;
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
    let text = format!("format = {FORMAT}\nbackend = \"{backend}\"\nobject_format = \"sha1\"\n");
    durable::write_atomic(&root.join(LAYOUT_FILE), text.as_bytes())
}

/// Refuses a directory that is not a store, and a store in another format than this build's.
pub(crate) fn check_layout(root: &Path) -> Result<()> {
    let path = root.join(LAYOUT_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::Refused(format!("{} is not a loom-vcs store: it has no {LAYOUT_FILE}", root.display())));
        }
        Err(e) => return Err(Error::io(path.display())(e)),
    };
    let format = text.lines().filter_map(|line| line.split_once('=')).find(|(key, _)| key.trim() == "format");
    match format.map(|(_, value)| value.trim()) {
        Some(format) if format == FORMAT.to_string() => Ok(()),
        format => Err(Error::Refused(format!(
            "{} is in store format {}; this build only knows format {FORMAT}",
            root.display(),
            format.unwrap_or("unknown")
        ))),
    }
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
        op_heads_store: &|_, _, root_op| {
            StoreHead::first(root_op.clone()).install(root).map_err(|e| BackendInitError(e.into()))?;
            Ok(Box::new(VcsOpHeadsStore::new(root)))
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
    pub(crate) op_heads: Arc<VcsOpHeadsStore>,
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
            op_store: Arc::new(VcsOpStore(SimpleOpStore::load(&repo_dir.join("op_store"), root_data))),
            op_heads: Arc::new(VcsOpHeadsStore::new(root)),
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

/// Sets aside head markers of jj's metadata table whose table file is missing or damaged, which only a hand on the
/// store's files does. jj then rebuilds each commit's entry from the commit itself: the change id is a commit header
/// and the predecessors are in the operation log.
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
        match durable::table_parent(&extras.join(&name)) {
            Ok(Some(parent)) => name = parent,
            Ok(None) => return true,
            Err(_) => return false,
        }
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
    backend: Arc<VcsGitBackend>,
    stores: JjStores,
    provenance: Arc<ProvenanceLog>,
    durability: Arc<Durability>,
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
        // Made here, so its name is as durable as the store. What is added to it later is flushed by the file alone.
        let provenance = root.join(ProvenanceLog::FILE);
        std::fs::write(&provenance, "").map_err(Error::io(provenance.display()))?;
        DiskNodes::init(root)?;
        // `store.toml` certifies the layout, so everything it certifies is durable first.
        durable::sync_tree(root)?;
        durable::barrier(root)?;
        write_layout(root, "git")
    }

    pub(crate) fn open(root: &Path, settings: &UserSettings, keep_policy: KeepPolicy) -> Result<Self> {
        check_layout(root)?;
        let git_dir = root.join(BRIDGE_DIR);
        set_aside_dangling_extras_heads(root)?;
        let incoming = Incoming::take(root)?;
        let git = GitBackend::load(&git_backend_settings(settings), incoming.store_dir());
        let durability = Arc::new(Durability::new(root, &git_dir, incoming));
        let provenance = Arc::new(ProvenanceLog::new(root));
        let git = git.ctx("loading the git backend")?;
        let backend = Arc::new(VcsGitBackend::new(git, durability.clone(), provenance.clone()));
        let stores = JjStores::load(root, backend.root_commit_id())?;
        Ok(Self {
            root: root.to_path_buf(),
            git_dir,
            settings: settings.clone(),
            backend,
            stores,
            provenance,
            durability,
            keep_policy,
            published: AtomicU64::new(0),
            maintenance_error: Mutex::new(None),
        })
    }

    pub(crate) fn git_backend(&self) -> &GitBackend {
        self.backend.git()
    }

    /// Recovery for the store's owner, once when it starts: a torn provenance tail and locks left by dead processes
    /// are set aside into `torn/`, never deleted. Opening a store does neither: any process opens it, and a lock that
    /// looks old may belong to a git that was paused while the machine slept.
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
            report.folded = self.try_fold();
        }
        Ok(report)
    }

    /// Puts everything written so far into the store, for something outside it that is about to name it.
    pub(crate) fn settle(&self) -> Result<()> {
        self.durability.settle()
    }

    /// The current head.
    pub(crate) fn head(&self) -> Result<StoreHead> {
        StoreHead::read(&self.root)
    }

    /// The publisher's last step, under the store lock (`_lock`): when `HEAD` is still at `base_version`, makes
    /// everything the write put down durable, then current the head naming `op` (a content write; a records-only write
    /// keeps the operation) and, when given, the records at a new root. `None` when another write came first, naming
    /// nothing.
    pub(crate) fn publish(
        &self,
        _lock: &StoreLock,
        base_version: u64,
        op: Option<&OperationId>,
        records: Option<(&mut DiskNodes, Root)>,
    ) -> Result<Option<StoreHead>> {
        let base = self.head()?;
        if base.version != base_version {
            return Ok(None);
        }
        // A records-only write that wrote no object, such as a lane's state moving on, has nothing of git's or jj's
        // to make durable.
        if op.is_some() || !self.durability.nothing_written() {
            self.durability.place_written()?;
        }
        let mut head = StoreHead { version: base.version + 1, op: op.unwrap_or(&base.op).clone(), ..base };
        if let Some((nodes, root)) = records {
            head.written_since_sweep += nodes.place(root)?;
            head.records = root;
        }
        if op.is_some() {
            let jj = self.root.join(REPO_DIR);
            for dir in JJ_WRITES {
                durable::sync_dir(&jj.join(dir))?;
            }
        }
        head.install(&self.root)?;
        Ok(Some(head))
    }

    /// Where the keep refs of the commits written so far end, for `forget_unpublished`.
    pub(crate) fn refs_mark(&self) -> u64 {
        self.durability.refs_mark()
    }

    /// Forgets the keep refs of the commits written since `mark`, by a write that was never published.
    pub(crate) fn forget_unpublished(&self, mark: u64) {
        self.durability.forget_refs_since(mark)
    }

    /// Fails when anything the commits `tips` reach is missing, as far as no ref vouches for it: a ref is made only
    /// once everything under it is in the store.
    pub(crate) fn check_history(&self, tips: &[CommitId]) -> Result<()> {
        let tips: String = tips.iter().map(|tip| format!("{}\n", tip.hex())).collect();
        let args = ["rev-list", "--objects", "--quiet", "--stdin", "--not", "--all"];
        git_cmd::run_with_input(&self.git_dir, args, tips.as_bytes()).map(drop)
    }

    /// Takes in commits that `git` put into the store, which need a keep ref like those jj writes. Called under the
    /// writer that publishes them, so a write it refuses forgets the keep refs with the rest.
    pub(crate) fn keep_imported(&self, tips: &[CommitId]) -> Result<()> {
        self.backend.git().import_head_commits(tips).ctx("recording the imported commits")?;
        tips.iter().for_each(|tip| self.durability.keep_ref(&tip.hex()));
        Ok(())
    }

    /// Waits for, and takes, a lock between processes on the store. It is released when the file is dropped, or when
    /// the process dies.
    pub(crate) fn lock(&self, name: &str) -> Result<std::fs::File> {
        let path = self.git_dir.join(name);
        let mut options = std::fs::OpenOptions::new();
        let file = options.create(true).truncate(false).write(true).open(&path).map_err(Error::io(path.display()))?;
        file.lock().map_err(Error::io(path.display()))?;
        Ok(file)
    }

    /// Points each ref at its commit, which must be in the store with everything under it. Durable when this returns.
    pub(crate) fn set_refs(&self, refs: &[(String, String)]) -> Result<()> {
        // Some objects may have been put there by a writer killed before it made sure of their names.
        self.durability.flush_object_names()?;
        let updates: String = refs.iter().map(|(name, id)| format!("update {name} {id}\n")).collect();
        git_cmd::run_with_input(&self.git_dir, ["update-ref", "--stdin"], updates.as_bytes())?;
        let mut dirs = BTreeSet::new();
        for (name, _) in refs {
            dirs.extend(Path::new(name).ancestors().skip(1).map(|dir| self.git_dir.join(dir)));
        }
        dirs.iter().try_for_each(|dir| durable::sync_dir(dir))?;
        durable::barrier(&self.git_dir)
    }

    /// Removes a ref that only records something.
    pub(crate) fn drop_ref(&self, name: &str) -> Result<()> {
        git_cmd::run(&self.git_dir, ["update-ref", "-d", name])?;
        durable::sync_dir(self.git_dir.join(name).parent().expect("a directory above"))?;
        durable::barrier(&self.git_dir)
    }

    /// The commits of the refs under `prefix`, by the rest of their names. Read in process: the publisher reads the
    /// push records on every content write.
    pub(crate) fn refs(&self, prefix: &str) -> Result<BTreeMap<String, CommitId>> {
        let repo = gix::open_opts(&self.git_dir, gix::open::Options::isolated()).ctx("opening the bridge")?;
        let refs = repo.references().ctx("reading refs")?;
        let mut found = BTreeMap::new();
        for reference in refs.prefixed(prefix).ctx("reading refs")? {
            let reference = reference.ctx("reading a ref")?;
            let name = reference.name().as_bstr().to_string();
            if let (Some(rest), Some(id)) = (name.strip_prefix(prefix), reference.target().try_id()) {
                found.insert(rest.to_string(), CommitId::from_bytes(id.as_bytes()));
            }
        }
        Ok(found)
    }

    /// Whether this store wrote the commit: who wrote it is recorded then, and by nothing else. A rewrite another store
    /// made as well gets an id of its own here, as the engine never writes a commit it knows with another history.
    pub(crate) fn wrote(&self, id: &CommitId) -> Result<bool> {
        Ok(self.provenance.get(id.as_bytes())?.is_some())
    }

    /// The archive-commit time: the store's clock, which tests fix.
    fn now(&self) -> (i64, i32) {
        let ts = self.settings.signature().timestamp;
        (ts.timestamp.0.div_euclid(1000), ts.tz_offset)
    }

    /// Folds every keep ref into the archive chain now.
    pub(crate) fn fold_keep_refs(&self) -> Result<FoldReport> {
        keep::fold(self, self.now())
    }

    pub(crate) fn keep_ref_count(&self) -> Result<usize> {
        Ok(keep::keep_refs(&self.git_dir)?.len())
    }

    /// Folds, for a caller whose own work a failed fold must not fail: the error is kept for `maintenance_error` and
    /// the next check tries again. Returns how many keep refs were folded.
    fn try_fold(&self) -> usize {
        let (folded, error) = match self.fold_keep_refs() {
            Ok(report) => (report.folded, None),
            Err(e) => (0, Some(e.to_string())),
        };
        *self.maintenance_error.lock().unwrap_or_else(|e| e.into_inner()) = error;
        folded
    }

    /// Runs after each published operation.
    pub(crate) fn after_publish(&self) {
        let n = self.published.fetch_add(1, Ordering::Relaxed) + 1;
        // The first operation of each process checks too, so short-lived callers cannot keep a store past the bound.
        if n != 1 && !n.is_multiple_of(self.keep_policy.check_every.max(1)) {
            return;
        }
        if keep::loose_keep_ref_count(&self.git_dir) <= self.keep_policy.max_keep_refs {
            return;
        }
        self.try_fold();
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
        // Packs reachable loose objects into a new pack. The loose copies are removed only once the pack's name is as
        // durable as its content, so a power cut can never lose both; unreachable loose objects stay as they are.
        // Packs are never merged: every call, and every import, adds one for later reads to look through. A process
        // can read only about 32 more than there were when it opened the store, so one that stays open has to open it
        // again before that.
        git_cmd::run(&self.git_dir, ["repack", "-q"])?;
        self.durability.flush()?;
        kill_point("maintain.packed");
        git_cmd::run(&self.git_dir, ["prune-packed", "--quiet"])?;
        kill_point("maintain.pruned");
        Ok(report)
    }
}

/// The store's clock in seconds since the epoch (fixed in tests, so nothing reads the wall clock there).
fn clock_secs(settings: &UserSettings) -> i64 {
    settings.signature().timestamp.timestamp.0.div_euclid(1000)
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
    set_aside(root, lock, "locks")?;
    Ok(true)
}

/// Moves a file of the store into `torn/<what>/`, named after the path it had.
fn set_aside(root: &Path, file: &Path, what: &str) -> Result<()> {
    let dir = root.join(TORN_DIR).join(what);
    std::fs::create_dir_all(&dir).map_err(Error::io(dir.display()))?;
    let name = file.strip_prefix(root).unwrap_or(file).to_string_lossy().replace(['/', '\\'], "%");
    std::fs::rename(file, free_name(&dir.join(name))).map_err(Error::io(file.display()))
}

/// `path`, or the first of `path.1`, `path.2`, ... when something has that name.
fn free_name(path: &Path) -> PathBuf {
    let mut name = path.to_path_buf();
    for n in 1.. {
        if name.symlink_metadata().is_err() {
            break;
        }
        name = PathBuf::from(format!("{}.{n}", path.display()));
    }
    name
}

/// What jj's repository loader needs, and the git edge.
impl GitStore {
    pub(crate) fn backend(&self) -> Box<dyn Backend> {
        Box::new(Shared(self.backend.clone()))
    }

    pub(crate) fn op_store(&self) -> Arc<dyn OpStore> {
        self.stores.op_store.clone()
    }

    pub(crate) fn op_heads_store(&self) -> Arc<dyn OpHeadsStore> {
        self.stores.op_heads.clone()
    }

    pub(crate) fn index_store(&self) -> Arc<dyn IndexStore> {
        self.stores.index.clone()
    }

    pub(crate) fn workspace_store(&self) -> Arc<dyn WorkspaceStore> {
        self.stores.workspace.clone()
    }

    pub(crate) fn submodule_store(&self) -> Arc<dyn SubmoduleStore> {
        self.stores.submodule.clone()
    }

    /// Copies the commit that `git_ref` names in the repository at `path`, with all its ancestors, and keeps it under
    /// `kept`. That repository is only read. The caller takes the commit in with `keep_imported` under its writer.
    pub(crate) fn import_git(&self, path: &Path, git_ref: &str, kept: &str) -> Result<CommitId> {
        let repo = crate::engine::bridge::open_git_readonly(path)?;
        let tip = repo
            .find_reference(git_ref)
            .ctx("finding the git ref")?
            .peel_to_commit()
            .ctx("peeling the git ref to a commit")?
            .id;
        // jj's git backend reads commits from the store's own repository, so the objects are copied there, read
        // through gix: git itself never runs on the clone. Nothing reaches the engine before its trees are
        // checked; until then no ref names the copied objects.
        let id = CommitId::from_bytes(tip.as_bytes());
        object_copy::copy_reachable(&repo, &self.git_dir, tip, true)?;
        if self.check_history(std::slice::from_ref(&id)).is_err() {
            // A commit the store already had lacks something under it, which the clone has.
            object_copy::copy_reachable(&repo, &self.git_dir, tip, false)?;
            self.check_history(std::slice::from_ref(&id))?;
        }
        if let Some(problem) = import_check::check_new_trees(&self.git_dir, &id.hex())? {
            // One ref per refused commit, so a later refusal never leaves an earlier one unreachable.
            let refused = format!("refs/loom-vcs/refused/{}/{}", kept.trim_start_matches("refs/"), id.hex());
            self.set_refs(&[(refused.clone(), id.hex())])?;
            return Err(Error::Refused(format!(
                "{git_ref} (commit {}) cannot be imported: {problem}. Its objects are kept in the store under {refused}",
                id.hex()
            )));
        }
        self.set_refs(&[(kept.to_string(), id.hex())])?;
        kill_point("import.fetched");
        Ok(id)
    }

    /// The store's git repository.
    pub(crate) fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// What was recorded about who wrote the commit.
    pub(crate) fn provenance(&self, commit: &CommitId) -> Result<BTreeMap<String, String>> {
        Ok(self.provenance.get(commit.as_bytes())?.unwrap_or_default())
    }

    pub(crate) fn fsck(&self, depth: FsckDepth) -> Result<FsckReport> {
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
            network: crate::network::Network::isolated(),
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
    fn a_fold_that_removed_the_directory_of_keep_refs_does_not_fail_the_next_publish() {
        let (_dir, store) = store();
        let _context = context();
        let root = store.backend.root_commit_id().clone();
        let tree = tree_with(&store, "f", b"x\n");
        let write = |change| block_on(store.backend.write_commit(commit_on(root.clone(), tree.clone(), change), None));
        write(3).unwrap();
        store.durability.flush().unwrap();
        let (id, _) = write(4).unwrap();

        let other = GitStore::open(&store.root, &store.settings, KeepPolicy::default()).unwrap();
        assert_eq!(other.fold_keep_refs().unwrap().folded, 1);
        assert!(!store.git_dir.join("refs/jj/keep").exists(), "git removed the emptied directory");

        store.durability.flush().unwrap();
        assert!(store.git_dir.join("refs/jj/keep").join(id.hex()).exists());
        assert!(block_on(other.backend.read_commit(&id)).is_ok());
    }

    #[test]
    fn what_was_never_published_is_set_aside_and_stays_out_of_the_store() {
        let (_dir, store) = store();
        let _context = context();
        let root = store.backend.root_commit_id().clone();
        let tree = tree_with(&store, "f", b"never published\n");
        let (id, _) = block_on(store.backend.write_commit(commit_on(root, tree, 5), None)).unwrap();
        // Another process leaves what this one is still writing alone.
        let other = GitStore::open(&store.root, &store.settings, KeepPolicy::default()).unwrap();
        assert!(block_on(other.backend.read_commit(&id)).is_err());
        drop(other);
        let (dir, settings) = (store.root.clone(), store.settings.clone());
        assert!(block_on(store.backend.read_commit(&id)).is_ok());
        drop(store);

        let next = GitStore::open(&dir, &settings, KeepPolicy::default()).unwrap();
        assert!(block_on(next.backend.read_commit(&id)).is_err());
        let hex = id.hex();
        let object = Path::new("objects").join(&hex[..2]).join(&hex[2..]);
        // A process another test is just starting shares the lock for a moment, and then the next one to open the store
        // finds the leftovers.
        let places = [dir.join(TORN_DIR).join("incoming"), dir.join("incoming/0/git")];
        assert!(places.iter().any(|place| place.join(&object).exists()), "kept for whoever looks for it");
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
    fn a_store_in_another_format_or_without_a_layout_file_is_refused() {
        let (_dir, store) = store();
        let layout = store.root.join(LAYOUT_FILE);
        let text = std::fs::read_to_string(&layout).unwrap();
        let opened = || GitStore::open(&store.root, &store.settings, KeepPolicy::default());
        for other in [FORMAT - 1, FORMAT + 1] {
            std::fs::write(&layout, text.replace(&format!("format = {FORMAT}\n"), &format!("format = {other}\n")))
                .unwrap();
            let err = opened().unwrap_err().to_string();
            assert!(err.contains(&format!("store format {other}")), "{err}");
        }
        std::fs::remove_file(&layout).unwrap();
        assert!(opened().unwrap_err().to_string().contains("not a loom-vcs store"));
    }
}
