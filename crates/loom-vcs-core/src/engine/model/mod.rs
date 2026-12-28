//! The model over any store: changes, working copies, snapshots, rebase, conflicts as data and the operation log.
//! Everything outside the engine sees only the types declared here.

mod carry;
mod diff;
mod invariants;
mod landing;
mod nested;
mod place;
mod publisher;
mod revs;
mod rewrite;
pub(crate) mod settings;
pub(crate) mod signing;
mod undo;
mod versions;
mod working_copy;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt as _;
use jj_lib::backend::{ChangeId, CommitId, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::lock::FileLock;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::{GitRefNameBuf, RefName, WorkspaceNameBuf};
use jj_lib::repo::{ReadonlyRepo, Repo as _, RepoLoader};
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset::RevsetExpression;
use jj_lib::rewrite::{CommitRewriter, RewriteRefsOptions};
use jj_lib::settings::SignBehavior;
use jj_lib::settings::UserSettings;
use jj_lib::signing::{Signer, SigningBackend};
use jj_lib::transaction::Transaction;

pub(in crate::engine) use self::carry::{apply_capture, save_tree, write_backup};
use self::carry::{restack, write_unique};
pub(in crate::engine) use self::invariants::{Immutable, only_commit, visible_commits};
pub(in crate::engine) use self::publisher::Writer;
pub use self::settings::{Identity, StoreOptions};
pub use self::signing::{SignCallback, SignFn};
pub use self::undo::{ModelReport, UndoTarget};
pub(in crate::engine) use self::versions::DESCRIPTION_CONFLICT;
pub use self::versions::{ChangeNote, Landed, Landing, Note};
use super::store::{BackendKind, FsckDepth, FsckReport};
use super::store_git::head::StoreHead;
use super::store_git::locks::{Holder, OPEN_WAIT, OpenHold, StoreLock};
use super::store_git::sweep::SweepReport;
use super::store_git::{self, FoldReport, GitStore, RecoveryReport, durable};
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;
use crate::network::Network;

/// In a working copy's state directory: the canonical path of the directory the state belongs to.
const WC_PATH_FILE: &str = "loom-vcs-path";
/// In a working copy's state directory: the operation that made the working copy.
const WC_OP_FILE: &str = "loom-vcs-op";

/// Who and what caused an operation. Recorded on the operation, never in a commit.
pub type Provenance = BTreeMap<String, String>;
/// One change as the engine sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeInfo {
    /// The change id, in jj's letter form (`kxzqmotsrnpw...`).
    pub change_id: String,
    /// The current commit of the change (hex).
    pub commit_id: String,
    pub parent_commit_ids: Vec<String>,
    pub description: String,
    /// Paths with unresolved conflicts; empty when the change is resolved.
    pub conflicted_paths: Vec<String>,
}

/// One operation in the operation log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpInfo {
    pub id: String,
    pub parent_ids: Vec<String>,
    pub description: String,
    pub is_snapshot: bool,
    pub attributes: BTreeMap<String, String>,
}

/// What a snapshot of a working copy did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotOutcome {
    /// The operation that recorded new content, if anything changed.
    pub op_id: Option<String>,
    /// The working copy's change after the snapshot.
    pub change: ChangeInfo,
    /// What to tell whoever works there when the change moved (a rebase, an undo) and the files are still the old
    /// ones.
    pub behind: Option<String>,
    /// Whether an update wrote the moved change's files.
    pub updated_files: bool,
    /// Directories holding their own repository. Files the change did not have before are not part of it (as in git),
    /// and are saved in a hidden backup commit (`nested_backup`).
    pub nested_repos: Vec<String>,
}

/// One file for an archive commit.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveFile<'a> {
    pub path: &'a str,
    pub bytes: &'a [u8],
    pub executable: bool,
}

/// Size and shape of a store on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub files: u64,
    pub bytes: u64,
    pub git_refs: u64,
    pub git_loose_objects: u64,
    pub git_pack_files: u64,
    pub op_store_files: u64,
}

/// A revision named by the caller.
#[derive(Clone, Debug)]
pub enum Rev<'a> {
    /// A commit, by full hex id.
    Commit(&'a str),
    /// The single visible commit of a change, by full change id in letter form.
    Change(&'a str),
    /// The change a working copy edits.
    WorkingCopy(&'a str),
    /// A local bookmark (branch) by name.
    Bookmark(&'a str),
}

/// One repository's history on this device: a store plus the model operations on it.
pub struct Repo {
    root: PathBuf,
    /// The store held open for as long as this handle lives.
    _open: OpenHold,
    /// Told who holds the store lock when a write has to wait for it.
    waiting: Option<Arc<WaitFn>>,
    settings: UserSettings,
    store: GitStore,
    loader: RepoLoader,
    /// Whether the person's signing callback is set: then sealed changes are signed.
    signs: bool,
    network: Network,
}

/// A store this process holds alone, from `Repo::open_alone`: what may run only while no other process can capture
/// into the store hangs on this type, so a store opened shared cannot reach it.
///
/// ```compile_fail
/// # fn shared(root: &std::path::Path, opts: &loom_vcs_core::engine::StoreOptions) {
/// let repo = loom_vcs_core::engine::Repo::open(root, opts).unwrap();
/// repo.anchored(|| Ok(())).unwrap();
/// # }
/// ```
pub struct Alone(Repo);

impl Alone {
    /// Runs `collect`, git's garbage collection over `git_dir`, with every tree the records name kept reachable. Only
    /// alone: a capture running meanwhile could reuse an object the collection removes.
    pub fn anchored<T>(&self, collect: impl FnOnce() -> Result<T>) -> Result<T> {
        self.0.store.anchored(&self.0.lock_store()?, collect)
    }
}

impl std::ops::Deref for Alone {
    type Target = Repo;

    fn deref(&self) -> &Repo {
        &self.0
    }
}

/// What a writer is told when it has to wait for the store lock: who holds it, when its record could be read.
pub type WaitFn = dyn Fn(Option<&Holder>) + Send + Sync;

pub(crate) fn block_on<F: std::future::Future>(f: F) -> F::Output {
    pollster::block_on(f)
}

pub(crate) fn to_hex(id: &CommitId) -> String {
    id.hex()
}

impl Repo {
    /// Creates a new store in `root`, which must not exist yet.
    pub fn init(root: &Path, kind: BackendKind, opts: &StoreOptions) -> Result<Self> {
        let already_exists = || Error::Refused(format!("{} already exists", root.display()));
        if root.exists() {
            return Err(already_exists());
        }
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent).map_err(Error::io(parent.display()))?;
        }
        // Made beside `root` and moved there whole, so one cut short is nobody's store and blocks no other attempt.
        let stage = place::stage_of_its_own(root, "init")?;
        std::fs::create_dir(stage.join("wc")).map_err(Error::io(stage.display()))?;
        let settings = settings::user_settings(opts)?;
        match kind {
            BackendKind::Git => GitStore::init(&stage, &settings)?,
        }
        kill_point("store.init.before");
        // Another process may have been faster. What a rename replaces is an empty directory at most.
        if let Err(e) = std::fs::rename(&stage, root) {
            std::fs::remove_dir_all(&stage).map_err(Error::io(stage.display()))?;
            return Err(if root.exists() { already_exists() } else { Error::io(root.display())(e) });
        }
        durable::sync_parents(root)?;
        durable::barrier(root)?;
        kill_point("store.init.after");
        Self::open(root, opts)
    }

    /// Opens an existing store, waiting a couple of seconds while `gc` holds it alone. A copy of a store's directory
    /// replaces the original: both are the same writer to a remote, so either may drop what the other pushed.
    pub fn open(root: &Path, opts: &StoreOptions) -> Result<Self> {
        Self::open_within(root, opts, OPEN_WAIT)
    }

    /// `open`, waiting at most `wait` while `gc` holds the store alone, then refusing as busy. A hook that saves
    /// passes its save's budget.
    pub fn open_within(root: &Path, opts: &StoreOptions, wait: std::time::Duration) -> Result<Self> {
        store_git::check_layout(root)?;
        Self::open_held(root, opts, OpenHold::shared(root, wait)?)
    }

    /// Opens a store nobody else has open, and keeps it so: refused as busy, naming who has it open, when anyone does.
    /// For what must see the store still, such as removing what nothing names.
    pub fn open_alone(root: &Path, opts: &StoreOptions) -> Result<Alone> {
        store_git::check_layout(root)?;
        Self::open_held(root, opts, OpenHold::alone(root)?).map(Alone)
    }

    fn open_held(root: &Path, opts: &StoreOptions, open: OpenHold) -> Result<Self> {
        let settings = settings::user_settings(opts)?;
        let store = match store_git::recorded_backend(root)?.as_str() {
            "git" => GitStore::open(root, &settings, opts.keep)?,
            other => {
                return Err(Error::Refused(format!(
                    "{} uses the commit store {other:?}, which this build does not include",
                    root.display()
                )));
            }
        };
        let jj_store = jj_lib::store::Store::new(
            store.backend(),
            Signer::new(
                opts.signer.clone().map(|f| Box::new(signing::CallbackSigner::new(f)) as Box<dyn SigningBackend>),
                vec![],
            ),
            settings.merge_options().ctx("reading merge options")?,
        );
        let loader = RepoLoader::new(
            settings.clone(),
            jj_store,
            store.workspace_store(),
            store.op_store(),
            store.op_heads_store(),
            store.index_store(),
            store.submodule_store(),
        );
        let network = opts.network.clone();
        Ok(Self {
            root: root.to_path_buf(),
            _open: open,
            waiting: None,
            settings,
            store,
            loader,
            signs: opts.signer.is_some(),
            network,
        })
    }

    /// Sets what a write is told when it has to wait for the store lock.
    pub fn on_wait(&mut self, waiting: Arc<WaitFn>) {
        self.waiting = Some(waiting);
    }

    /// Takes the store lock, telling `on_wait`'s callback when it has to wait.
    pub(in crate::engine) fn lock_store(&self) -> Result<StoreLock> {
        self.lock_store_until(None)
    }

    /// The store lock, or `busy` once `until` passes without it.
    pub(in crate::engine) fn lock_store_until(&self, until: Option<Instant>) -> Result<StoreLock> {
        let waiting = |holder: Option<&Holder>| {
            if let Some(waiting) = &self.waiting {
                waiting(holder);
            }
        };
        StoreLock::take(&self.root, &waiting, until)
    }

    pub fn kind(&self) -> BackendKind {
        BackendKind::Git
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The bare git repository of the store.
    pub fn git_dir(&self) -> PathBuf {
        self.store.git_dir().to_path_buf()
    }

    /// The history at the operation `HEAD` names. A read never merges and never writes.
    pub(in crate::engine) fn head(&self) -> Result<Arc<ReadonlyRepo>> {
        self.load_head(&self.store.head()?)
    }

    fn load_head(&self, head: &StoreHead) -> Result<Arc<ReadonlyRepo>> {
        self.history_at(&head.op)
    }

    /// The history at a published operation.
    pub(in crate::engine) fn history_at(&self, op: &OperationId) -> Result<Arc<ReadonlyRepo>> {
        let op = block_on(self.loader.load_operation(op)).ctx("loading an operation")?;
        block_on(self.loader.load_at(&op)).ctx("loading the store")
    }

    /// jj's view of the commit store, for the engine's own tree and commit types.
    pub(in crate::engine) fn jj_store(&self) -> &Arc<jj_lib::store::Store> {
        self.loader.store()
    }

    /// Removes the record nodes no head names any more, unless another sweep is running. For maintenance and for the
    /// commands a person or an agent runs, never for a hook.
    pub fn sweep(&self) -> Result<SweepReport> {
        self.store.sweep(&|| self.lock_store())
    }

    /// `sweep`, when more nodes were written since the last one than it left.
    pub fn sweep_if_due(&self) -> Result<SweepReport> {
        self.store.sweep_if_due(&|| self.lock_store())
    }

    pub(in crate::engine) fn git_store(&self) -> &GitStore {
        &self.store
    }

    pub(in crate::engine) fn network(&self) -> &Network {
        &self.network
    }

    /// The provenance recorded when a revision's commit was written (empty for commits imported from git).
    pub fn provenance(&self, rev: &Rev<'_>) -> Result<Provenance> {
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        self.store.provenance(commit.id())
    }

    /// Checks the store's consistency; an empty `problems` list means it is consistent.
    pub fn fsck(&self, depth: FsckDepth) -> Result<FsckReport> {
        let report = self.store.fsck(depth)?;
        if depth == FsckDepth::Reindex {
            // Rebuilt now, so a rebuild error is reported here and the next caller does not pay for it.
            self.head()?;
        }
        Ok(report)
    }

    /// Recovery for the store's owner when it starts: torn tails and locks left by dead processes are set aside.
    pub fn recover(&self) -> Result<RecoveryReport> {
        self.store.recover()
    }

    /// Folds keep refs past the bound into the archive chain and packs loose objects. Nothing is pruned.
    pub fn maintain(&self) -> Result<FoldReport> {
        self.store.maintain()
    }

    /// Folds every keep ref into the archive chain now.
    pub fn fold_keep_refs(&self) -> Result<FoldReport> {
        self.store.fold_keep_refs()
    }

    /// The number of keep refs (one per commit written since the last fold).
    pub fn keep_ref_count(&self) -> Result<usize> {
        self.store.keep_ref_count()
    }

    /// The last error from maintenance run after an operation, if the last run failed.
    pub fn maintenance_error(&self) -> Option<String> {
        self.store.maintenance_error()
    }

    pub(in crate::engine) fn resolve(&self, repo: &ReadonlyRepo, rev: &Rev<'_>) -> Result<Commit> {
        let store = repo.store();
        let id = match rev {
            Rev::Commit(hex) => {
                let id = CommitId::try_from_hex(hex).ok_or_else(|| Error::NotFound(format!("commit {hex}")))?;
                // The bridge also holds commits the engine never took in: a refused import keeps its objects, and
                // their trees may be ones jj cannot read. Whoever wrote a commit that no operation names may have been
                // killed first, and what it lacks is not known. Only commits in the engine's history resolve.
                if !block_on(repo.index().has_id(&id)).ctx("looking up a commit")? {
                    return Err(Error::NotFound(format!("commit {hex} is not in this store's history")));
                }
                id
            }
            Rev::Change(letters) => {
                let change = ChangeId::try_from_reverse_hex(letters)
                    .ok_or_else(|| Error::NotFound(format!("change {letters}")))?;
                let visible = visible_commits(repo, &change)?;
                match visible.as_slice() {
                    [one] => one.clone(),
                    [] => return Err(Error::NotFound(format!("change {letters}"))),
                    _ => {
                        return Err(Error::Refused(format!(
                            "change {letters} is divergent ({} commits)",
                            visible.len()
                        )));
                    }
                }
            }
            Rev::WorkingCopy(name) => repo
                .view()
                .get_wc_commit_id(&WorkspaceNameBuf::from(*name))
                .cloned()
                .ok_or_else(|| Error::NotFound(format!("working copy {name}")))?,
            Rev::Bookmark(name) => repo
                .view()
                .get_local_bookmark(RefName::new(name))
                .as_normal()
                .cloned()
                .ok_or_else(|| Error::NotFound(format!("bookmark {name}")))?,
        };
        store.get_commit(&id).ctx("reading a commit")
    }

    pub(in crate::engine) fn info(&self, commit: &Commit) -> Result<ChangeInfo> {
        let tree = commit.tree();
        let mut conflicted_paths = vec![];
        let mut conflicts = tree.conflicts();
        while let Some((path, value)) = block_on(conflicts.next()) {
            value.ctx("reading a conflict")?;
            conflicted_paths.push(path.as_internal_file_string().to_string());
        }
        Ok(ChangeInfo {
            change_id: commit.change_id().reverse_hex(),
            commit_id: to_hex(commit.id()),
            parent_commit_ids: commit.parent_ids().iter().map(to_hex).collect(),
            description: commit.description().to_string(),
            conflicted_paths,
        })
    }

    /// Describes a revision.
    pub fn show(&self, rev: &Rev<'_>) -> Result<ChangeInfo> {
        let repo = self.head()?;
        self.info(&self.resolve(&repo, rev)?)
    }

    /// All visible commits of a change (more than one means the change is divergent).
    pub fn change_commits(&self, change_letters: &str) -> Result<Vec<String>> {
        let repo = self.head()?;
        let change = ChangeId::try_from_reverse_hex(change_letters)
            .ok_or_else(|| Error::NotFound(format!("change {change_letters}")))?;
        let mut ids: Vec<String> = visible_commits(repo.as_ref(), &change)?.iter().map(to_hex).collect();
        ids.sort();
        Ok(ids)
    }

    /// The number of commits in a revision's history, the revision and the root commit included.
    pub fn ancestor_count(&self, rev: &Rev<'_>) -> Result<usize> {
        let repo = self.head()?;
        let tip = self.resolve(&repo, rev)?;
        let revset = RevsetExpression::commits(vec![tip.id().clone()])
            .ancestors()
            .evaluate(repo.as_ref())
            .ctx("evaluating ancestors")?;
        let mut stream = revset.stream();
        let mut n = 0;
        while let Some(id) = block_on(stream.next()) {
            id.ctx("walking ancestors")?;
            n += 1;
        }
        Ok(n)
    }

    /// The newest `limit` commits of a revision's history, newest first, each read from the store.
    pub fn log(&self, rev: &Rev<'_>, limit: usize) -> Result<Vec<ChangeInfo>> {
        let repo = self.head()?;
        let tip = self.resolve(&repo, rev)?;
        let revset = RevsetExpression::commits(vec![tip.id().clone()])
            .ancestors()
            .evaluate(repo.as_ref())
            .ctx("evaluating the log")?;
        let mut stream = revset.stream();
        let mut out = Vec::with_capacity(limit);
        while out.len() < limit {
            let Some(id) = block_on(stream.next()) else { break };
            let id = id.ctx("walking the log")?;
            let commit = repo.store().get_commit(&id).ctx("reading a commit")?;
            out.push(self.info(&commit)?);
        }
        Ok(out)
    }

    /// Reads a file of a revision. `None` when the path is absent; an error when it is conflicted.
    pub fn read_file(&self, rev: &Rev<'_>, path: &str) -> Result<Option<Vec<u8>>> {
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        let path = RepoPathBuf::from_internal_string(path).ctx("parsing a path")?;
        let value = block_on(commit.tree().path_value(&path)).ctx("reading a path")?;
        let Some(value) = value.as_resolved() else {
            return Err(Error::Refused(format!("{} is conflicted", path.as_internal_file_string())));
        };
        match value {
            None => Ok(None),
            Some(TreeValue::File { id, .. }) => {
                let mut reader = block_on(repo.store().read_file(&path, id)).ctx("reading a file")?;
                let mut buf = vec![];
                block_on(futures::AsyncReadExt::read_to_end(&mut reader, &mut buf)).ctx("reading a file")?;
                Ok(Some(buf))
            }
            Some(other) => Err(Error::Refused(format!("{} is not a file ({other:?})", path.as_internal_file_string()))),
        }
    }

    // ---- working copies ----

    /// The state directory of working copy `name`: `<store>/wc/<name in lower case>`. The name must be one plain path
    /// component, so it can never name a directory outside `wc/`. It is folded, and cannot end in a dot (Windows
    /// drops it), so two names that share a directory on some file system share it on every one, and
    /// `claim` refuses the second.
    fn wc_state_path(&self, name: &str) -> Result<PathBuf> {
        let plain = !name.is_empty()
            && name.len() <= 128
            && !name.ends_with('.')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !plain {
            return Err(Error::Refused(format!(
                "{name:?} is not a working-copy name: use letters, digits, '-', '_' and '.' only, and no '.' at the end"
            )));
        }
        Ok(self.root.join("wc").join(name.to_ascii_lowercase()))
    }

    /// The canonical path of a working copy's directory; one the state was not made for is refused.
    fn check_wc_path(name: &str, state: &Path, path: &Path) -> Result<PathBuf> {
        let bound =
            std::fs::read(state.join(WC_PATH_FILE)).map_err(|_| Error::NotFound(format!("working copy {name}")))?;
        let canonical = path.canonicalize().map_err(Error::io(path.display()))?;
        if bound != canonical.as_os_str().as_encoded_bytes() {
            return Err(Error::Refused(format!(
                "{} is not the directory of this working copy ({})",
                path.display(),
                String::from_utf8_lossy(&bound)
            )));
        }
        Ok(canonical)
    }

    /// Takes the lock on `what`, which no other process holds at the same time.
    fn lock(&self, what: &str) -> Result<FileLock> {
        let dir = self.root.join("locks");
        std::fs::create_dir_all(&dir).map_err(Error::io(dir.display()))?;
        FileLock::lock(dir.join(format!("{what}.lock"))).ctx("locking the store")
    }

    /// Takes the lock on the files of one working copy and their state.
    fn lock_wc(&self, name: &str) -> Result<FileLock> {
        self.wc_state_path(name)?;
        kill_point("wc.lock.before");
        self.lock(&format!("wc-{}", name.to_ascii_lowercase()))
    }

    /// Makes a new working copy `name` at `path` (an empty directory), editing a new change on top of `parent` (the
    /// root commit when `None`).
    pub fn add_working_copy(
        &self,
        name: &str,
        path: &Path,
        parent: Option<&Rev<'_>>,
        provenance: &Provenance,
    ) -> Result<ChangeInfo> {
        let root = self.root_commit_id();
        let root = Rev::Commit(&root);
        let parent = parent.unwrap_or(&root);
        self.create_working_copy(name, path, parent, &format!("add working copy {name}"), provenance, |tx, parent| {
            block_on(tx.repo_mut().check_out(name.into(), &parent)).ctx("starting the working copy's change")
        })
    }

    /// Makes a working copy `name` at `path` (an empty directory) that edits the existing change `rev`, to rebuild a
    /// deleted working copy or resume on another device.
    pub fn edit_working_copy(
        &self,
        name: &str,
        path: &Path,
        rev: &Rev<'_>,
        provenance: &Provenance,
    ) -> Result<ChangeInfo> {
        self.create_working_copy(name, path, rev, &format!("open working copy {name}"), provenance, |tx, commit| {
            block_on(tx.repo_mut().edit(name.into(), &commit)).ctx("opening the change for editing")?;
            Ok(commit)
        })
    }

    /// Makes a working copy with the files of `rev` out of sight and publishes it whole. The one step that makes it
    /// exist is publishing the operation that registers it, which comes last: until then no lookup finds the name, and
    /// what a killed attempt leaves (a hidden directory beside `path`, the state, files already moved to `path`) is
    /// nobody's. The next request for the name or the directory sets that aside and starts over.
    fn create_working_copy(
        &self,
        name: &str,
        path: &Path,
        rev: &Rev<'_>,
        description: &str,
        provenance: &Provenance,
        start: impl FnOnce(&mut Transaction, Commit) -> Result<Commit>,
    ) -> Result<ChangeInfo> {
        let state = self.wc_state_path(name)?;
        std::fs::create_dir_all(path).map_err(Error::io(path.display()))?;
        let target = path.canonicalize().map_err(Error::io(path.display()))?;
        let _names = self.lock("working-copies")?;
        let repo = self.head()?;
        self.claim(&repo, name, &state, &target)?;
        let files_of = self.resolve(&repo, rev)?;
        // Made before the state: state without it means its files were moved to `target`.
        let stage = place::stage(&target, "new")?;
        std::fs::create_dir(&state).map_err(Error::io(state.display()))?;
        // Its name is fenced with the file written next, before any of the copy's files can be durable.
        durable::sync_dir(&self.root.join("wc"))?;
        durable::write_atomic(&state.join(WC_PATH_FILE), target.as_os_str().as_encoded_bytes())?;
        let mut files = self.write_files(&state, &stage, &files_of.tree())?;
        self.save_state(&mut files, &state)?;
        durable::sync_tree(&stage)?;

        let writer = self.write(provenance)?;
        let mut tx = writer.head.start_transaction();
        let commit = start(&mut tx, self.resolve(&writer.head, rev)?)?;
        let operation = writer.write_operation(tx, description)?;
        durable::write_atomic(&state.join(WC_OP_FILE), operation.operation().id().hex().as_bytes())?;
        durable::order(&stage)?;
        // Only a rename on Unix replaces an empty directory; neither way replaces one that holds anything. The directory
        // is gone already when an interrupted copy's files were set aside with it.
        #[cfg(windows)]
        if let Err(e) = std::fs::remove_dir(&target)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(Error::io(target.display())(e));
        }
        std::fs::rename(&stage, &target).map_err(Error::io(target.display()))?;
        target.parent().map_or(Ok(()), durable::sync_dir)?;
        // Publishing fences only the store's disk, and the copy may be on another.
        durable::barrier(&target)?;
        writer.publish(operation)?;
        self.info(&commit)
    }

    /// Makes sure that neither `name` nor the directory `target` belongs to a working copy, and sets aside what an
    /// interrupted attempt left of either.
    fn claim(&self, repo: &ReadonlyRepo, name: &str, state: &Path, target: &Path) -> Result<()> {
        let registered = |folded: &str| {
            let mut names = repo.view().wc_commit_ids().keys().map(|n| n.as_str());
            names.find(|n| n.eq_ignore_ascii_case(folded))
        };
        match registered(name) {
            Some(same) if same == name => {
                return Err(Error::Refused(format!("working copy {name} already exists")));
            }
            Some(other) => {
                return Err(Error::Refused(format!(
                    "working copy {name} differs from the existing working copy {other} only in case"
                )));
            }
            None => {}
        }
        let all = self.root.join("wc");
        for entry in std::fs::read_dir(&all).map_err(Error::io(all.display()))? {
            let found = entry.map_err(Error::io(all.display()))?.path();
            let bound = match std::fs::read(found.join(WC_PATH_FILE)) {
                Ok(bound) => PathBuf::from(String::from_utf8_lossy(&bound).into_owned()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => PathBuf::new(),
                Err(e) => return Err(Error::io(found.display())(e)),
            };
            if found != state && bound != target {
                continue;
            }
            let found_name = found.file_name().unwrap_or_default().to_string_lossy();
            if let Some(owner) = registered(&found_name) {
                return Err(Error::Refused(format!("{} is the directory of working copy {owner}", target.display())));
            }
            if self.was_published(repo, &found)? {
                return Err(Error::Refused(format!(
                    "working copy {found_name} at {} was undone and its files are still there; restore the operation \
                     that made it, or use another name and directory",
                    bound.display()
                )));
            }
            // Elsewhere, what is in the directory now may be anybody's.
            let moved_in = bound == target && !place::beside(target, "new").exists();
            if moved_in && !place::is_empty_dir(target)? {
                place::set_aside(target, target)?;
            }
            let aside = self.root.join("wc-aside");
            std::fs::create_dir_all(&aside).map_err(Error::io(aside.display()))?;
            place::set_aside(&found, &aside.join(&*found_name))?;
        }
        if target.exists() && !place::is_empty_dir(target)? {
            return Err(Error::Refused(format!(
                "{} is not empty; a working copy is made in an empty directory",
                target.display()
            )));
        }
        Ok(())
    }

    /// Whether the operation that made a working copy is in the operation log, which is what tells a working copy that
    /// was undone from one that never existed.
    fn was_published(&self, repo: &ReadonlyRepo, state: &Path) -> Result<bool> {
        let made_by = std::fs::read_to_string(state.join(WC_OP_FILE));
        made_by.map_or(Ok(false), |operation| self.is_in_log(repo, &operation))
    }

    /// Whether an operation was published, undone or not.
    fn is_in_log(&self, repo: &ReadonlyRepo, operation: &str) -> Result<bool> {
        let mut log = Box::pin(jj_lib::op_walk::walk_ancestors(std::slice::from_ref(repo.operation())));
        while let Some(op) = block_on(log.next()) {
            if op.ctx("walking the operation log")?.id().hex() == operation {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Records the files of nested repositories in a hidden commit on top of the change, unless the last backup
    /// already holds exactly these files.
    fn back_up_nested(
        &self,
        tx: &mut Transaction,
        name: &str,
        on: &Commit,
        nested: &nested::NestedRepos,
    ) -> Result<()> {
        if nested.files.is_empty() {
            return Ok(());
        }
        let mut builder = MergedTreeBuilder::new(on.tree());
        for (path, value) in &nested.files {
            builder.set_or_remove_merge(path.clone(), value.clone()).ctx("adding a nested file")?;
        }
        let tree = block_on(builder.write_tree()).ctx("writing the nested backup tree")?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom-vcs/nested/{name}"));
        let previous = tx.repo().view().get_git_ref(&ref_name).as_normal().cloned();
        if let Some(previous) = previous {
            let previous = tx.repo().store().get_commit(&previous).ctx("reading the last nested backup")?;
            if previous.tree().tree_ids() == tree.tree_ids() {
                return Ok(());
            }
        }
        let message = format!("loom-vcs: files of nested repositories ({})", nested.dirs.join(", "));
        let backup = block_on(
            tx.repo_mut().new_commit(vec![on.id().clone()], tree).set_description(message).detach().write_hidden(),
        )
        .ctx("writing the nested backup")?;
        block_on(tx.repo_mut().index_commits(std::slice::from_ref(&backup))).ctx("indexing the nested backup")?;
        tx.repo_mut().set_git_ref_target(&ref_name, jj_lib::op_store::RefTarget::normal(backup.id().clone()));
        Ok(())
    }

    /// Writes an archive commit for a working copy that is closing: a hidden commit on top of `parent` whose tree
    /// holds exactly `files` (the ignored files worth keeping, by path relative to the working copy). It is kept by
    /// the ref `refs/loom-vcs/archive/<name>` in the operation log, never shown as a head, and an earlier archive of
    /// the same working copy stays its second parent, so no archive is ever dropped.
    pub fn write_archive(
        &self,
        name: &str,
        parent: &Rev<'_>,
        files: &[ArchiveFile<'_>],
        provenance: &Provenance,
    ) -> Result<String> {
        let writer = self.write(provenance)?;
        let parent = self.resolve(&writer.head, parent)?;
        let store = self.loader.store();
        let empty = MergedTree::resolved(store.clone(), store.empty_tree_id().clone());
        let mut builder = MergedTreeBuilder::new(empty);
        for file in files {
            let path = RepoPathBuf::from_internal_string(file.path).ctx("parsing a path")?;
            let id = block_on(store.write_file(&path, &mut futures::io::Cursor::new(file.bytes.to_vec())))
                .ctx("archiving a file")?;
            let value =
                TreeValue::File { id, executable: file.executable, copy_id: jj_lib::backend::CopyId::placeholder() };
            builder.set_or_remove(path, Some(value));
        }
        let tree = block_on(builder.write_tree()).ctx("writing the archive tree")?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom-vcs/archive/{name}"));
        let mut parents = vec![parent.id().clone()];
        if let Some(previous) = writer.head.view().get_git_ref(&ref_name).as_normal() {
            parents.push(previous.clone());
        }
        let mut tx = writer.head.start_transaction();
        let message = format!("loom-vcs: archived files of working copy {name}");
        let builder = tx.repo_mut().new_commit(parents, tree).set_description(message).detach();
        let archive = block_on(builder.write_hidden()).ctx("writing the archive commit")?;
        block_on(tx.repo_mut().index_commits(std::slice::from_ref(&archive))).ctx("indexing the archive commit")?;
        tx.repo_mut().set_git_ref_target(&ref_name, jj_lib::op_store::RefTarget::normal(archive.id().clone()));
        writer.commit(tx, &format!("archive working copy {name}"))?;
        Ok(to_hex(archive.id()))
    }

    /// The newest archive commit of a working copy, if it was archived.
    pub fn archive(&self, name: &str) -> Result<Option<String>> {
        let repo = self.head()?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom-vcs/archive/{name}"));
        Ok(repo.view().get_git_ref(&ref_name).as_normal().map(to_hex))
    }

    /// The hidden commit holding the files of nested repositories in a working copy, if any were found.
    pub fn nested_backup(&self, name: &str) -> Result<Option<String>> {
        let repo = self.head()?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom-vcs/nested/{name}"));
        Ok(repo.view().get_git_ref(&ref_name).as_normal().map(to_hex))
    }

    // ---- changes ----

    /// Sets the description (message) of the working copy's change.
    pub fn describe(&self, name: &str, message: &str, provenance: &Provenance) -> Result<ChangeInfo> {
        let writer = self.write(provenance)?;
        let commit = self.resolve(&writer.head, &Rev::WorkingCopy(name))?;
        let mut tx = writer.head.start_transaction();
        let behavior = if self.signs { SignBehavior::Own } else { SignBehavior::Drop };
        let builder = block_on(tx.repo_mut().rewrite_commit(&commit))
            .set_description(message)
            .set_sign_behavior(behavior)
            .detach();
        let new = block_on(write_unique(tx.repo_mut(), builder)).ctx("describing the change")?;
        writer.commit(tx, &format!("describe change {}", commit.change_id().reverse_hex()))?;
        self.info(&new)
    }

    /// Starts a new, empty change on top of the working copy's change; the working copy edits it from now on.
    pub fn new_change(&self, name: &str, provenance: &Provenance) -> Result<ChangeInfo> {
        let writer = self.write(provenance)?;
        let commit = self.resolve(&writer.head, &Rev::WorkingCopy(name))?;
        let mut tx = writer.head.start_transaction();
        // Starting the next change seals this one: with a signing callback set, it is signed first.
        let parent = if self.signs && commit.store_commit().secure_sig.is_none() {
            let builder = block_on(tx.repo_mut().rewrite_commit(&commit)).set_sign_behavior(SignBehavior::Own).detach();
            let sealed = block_on(write_unique(tx.repo_mut(), builder)).ctx("signing the sealed change")?;
            block_on(tx.repo_mut().rebase_descendants()).ctx("rebasing descendants")?;
            sealed
        } else {
            commit
        };
        let new = block_on(tx.repo_mut().check_out(WorkspaceNameBuf::from(name), &parent)).ctx("starting a change")?;
        writer.commit(tx, "new change")?;
        self.info(&new)
    }

    /// Signs a revision's commit as a store rewrite, for a commit that must be signed after it was made (protection
    /// turned on later). Its descendants are restacked onto the signed commit; those already signed stay signed.
    pub fn sign(&self, rev: &Rev<'_>, provenance: &Provenance) -> Result<ChangeInfo> {
        if !self.signs {
            return Err(Error::Unavailable("signing needs a signing callback in the store options".into()));
        }
        let writer = self.write(provenance)?;
        let commit = self.resolve(&writer.head, rev)?;
        if commit.id() == writer.head.store().root_commit_id() {
            return Err(Error::Refused("the root commit cannot be signed".into()));
        }
        let mut tx = writer.head.start_transaction();
        let builder = block_on(tx.repo_mut().rewrite_commit(&commit)).set_sign_behavior(SignBehavior::Force).detach();
        let signed = block_on(write_unique(tx.repo_mut(), builder)).ctx("signing the commit")?;
        // A descendant keeps exactly the signing it had, whoever wrote it: jj's own rule would re-sign only the
        // person's commits and drop the signature of anyone else's.
        let keep_signed = |c: &Commit| {
            if c.store_commit().secure_sig.is_some() { SignBehavior::Force } else { SignBehavior::Drop }
        };
        block_on(restack(tx.repo_mut(), vec![commit.id().clone()], keep_signed)).ctx("restacking descendants")?;
        writer.commit(tx, &format!("sign change {}", commit.change_id().reverse_hex()))?;
        self.info(&signed)
    }

    /// Writes a commit on top of `parent` with the given file contents, outside any working copy. Used for imports,
    /// fixtures and trunk moves.
    pub fn write_change(
        &self,
        parent: &Rev<'_>,
        files: &[(&str, Option<&[u8]>)],
        message: &str,
        provenance: &Provenance,
    ) -> Result<ChangeInfo> {
        let writer = self.write(provenance)?;
        let parent = self.resolve(&writer.head, parent)?;
        let mut builder = MergedTreeBuilder::new(parent.tree());
        for (path, content) in files {
            let path = RepoPathBuf::from_internal_string(*path).ctx("parsing a path")?;
            let value = match content {
                None => None,
                Some(bytes) => {
                    let id =
                        block_on(self.loader.store().write_file(&path, &mut futures::io::Cursor::new(bytes.to_vec())))
                            .ctx("writing a file")?;
                    Some(TreeValue::File { id, executable: false, copy_id: jj_lib::backend::CopyId::placeholder() })
                }
            };
            builder.set_or_remove(path, value);
        }
        let tree = block_on(builder.write_tree()).ctx("writing a tree")?;
        let mut tx = writer.head.start_transaction();
        let builder = tx.repo_mut().new_commit(vec![parent.id().clone()], tree).set_description(message).detach();
        let commit = block_on(write_unique(tx.repo_mut(), builder)).ctx("writing a commit")?;
        writer.commit(tx, message)?;
        self.info(&commit)
    }

    /// Points a local bookmark at a revision.
    pub fn set_bookmark(&self, bookmark: &str, rev: &Rev<'_>, provenance: &Provenance) -> Result<()> {
        let writer = self.write(provenance)?;
        let commit = self.resolve(&writer.head, rev)?;
        let mut tx = writer.head.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(bookmark),
            jj_lib::op_store::RefTarget::normal(commit.id().clone()),
        );
        writer.commit(tx, &format!("set bookmark {bookmark}"))?;
        Ok(())
    }

    /// Abandons a change: its commit is hidden, and what was above it moves onto its parents.
    pub fn abandon(&self, rev: &Rev<'_>, provenance: &Provenance) -> Result<()> {
        let writer = self.write(provenance)?;
        let commit = self.resolve(&writer.head, rev)?;
        let mut tx = writer.head.start_transaction();
        tx.repo_mut().record_abandoned_commit(&commit);
        writer.commit(tx, &format!("abandon change {}", commit.change_id().reverse_hex()))?;
        Ok(())
    }

    /// Moves `source` and its descendants onto `dest`. Always finishes: conflicts are recorded on the changes.
    /// Returns every rebased change.
    pub fn rebase(&self, source: &Rev<'_>, dest: &Rev<'_>, provenance: &Provenance) -> Result<Vec<ChangeInfo>> {
        let writer = self.write(provenance)?;
        let source = self.resolve(&writer.head, source)?;
        let dest = self.resolve(&writer.head, dest)?;
        // A change cannot move onto itself or onto its own descendant: the history would loop.
        if block_on(writer.head.index().is_ancestor(source.id(), dest.id())).ctx("checking ancestry")? {
            return Err(Error::Refused(format!(
                "change {} cannot be moved onto {}: that is the change itself or one of its descendants",
                source.change_id().reverse_hex(),
                to_hex(dest.id())
            )));
        }
        let mut tx = writer.head.start_transaction();
        // jj's `move_commits` writes each rebased commit itself, and refuses one whose id already exists, which is
        // what moving a stack back onto a parent it had within the same second produces. The same walk is done here
        // so every rewritten commit goes through `write_unique`.
        let new_parents = std::collections::HashMap::from([(source.id().clone(), vec![dest.id().clone()])]);
        let mut rebased: Vec<Commit> = vec![];
        block_on(tx.repo_mut().transform_descendants_with_options(
            vec![source.id().clone()],
            &RevsetExpression::none(),
            &new_parents,
            &RewriteRefsOptions::default(),
            async |mut rewriter| {
                if !rewriter.parents_changed() {
                    return Ok(());
                }
                let old = rewriter.old_commit().clone();
                let parents = rewriter.new_parents().to_vec();
                let builder = CommitRewriter::new(rewriter.repo_mut(), old.clone(), parents).rebase().await?.detach();
                rebased.push(write_unique(rewriter.repo_mut(), builder).await?);
                Ok(())
            },
        ))
        .ctx("rebasing")?;
        writer.commit(tx, &format!("rebase change {} onto {}", source.change_id().reverse_hex(), to_hex(dest.id())))?;
        // The commits this rebase wrote, not a lookup by change id: a divergent change has more than one.
        let mut out = rebased.iter().map(|c| self.info(c)).collect::<Result<Vec<_>>>()?;
        out.sort_by(|a, b| a.change_id.cmp(&b.change_id));
        Ok(out)
    }

    /// Resolves a conflicted path of a change by taking one side (0 = the first added side, as listed by the engine).
    pub fn resolve_take(&self, rev: &Rev<'_>, path: &str, side: usize, provenance: &Provenance) -> Result<ChangeInfo> {
        let writer = self.write(provenance)?;
        let commit = self.resolve(&writer.head, rev)?;
        let path = RepoPathBuf::from_internal_string(path).ctx("parsing a path")?;
        let tree = commit.tree();
        let value = block_on(tree.path_value(&path)).ctx("reading a path")?;
        if value.is_resolved() {
            return Err(Error::Refused(format!("{} is not conflicted", path.as_internal_file_string())));
        }
        let chosen = value.adds().nth(side).cloned().ok_or_else(|| Error::NotFound(format!("side {side}")))?;
        let mut builder = MergedTreeBuilder::new(tree);
        builder.set_or_remove(path, chosen);
        let new_tree = block_on(builder.write_tree()).ctx("writing the resolved tree")?;
        let mut tx = writer.head.start_transaction();
        let builder = block_on(tx.repo_mut().rewrite_commit(&commit)).set_tree(new_tree).detach();
        let new = block_on(write_unique(tx.repo_mut(), builder)).ctx("resolving")?;
        writer.commit(tx, "resolve conflict")?;
        self.info(&new)
    }

    /// The sides of a conflicted path, as file contents (`None` where a side deleted the file), in the order
    /// `resolve_take` numbers them.
    pub fn conflict_sides(&self, rev: &Rev<'_>, path: &str) -> Result<Vec<Option<Vec<u8>>>> {
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        let path = RepoPathBuf::from_internal_string(path).ctx("parsing a path")?;
        let value = block_on(commit.tree().path_value(&path)).ctx("reading a path")?;
        let mut sides = vec![];
        for side in value.adds() {
            sides.push(match side {
                None => None,
                Some(TreeValue::File { id, .. }) => {
                    let mut reader = block_on(repo.store().read_file(&path, id)).ctx("reading a side")?;
                    let mut buf = vec![];
                    block_on(futures::AsyncReadExt::read_to_end(&mut reader, &mut buf)).ctx("reading a side")?;
                    Some(buf)
                }
                Some(other) => {
                    return Err(Error::Refused(format!(
                        "a side of {} is not a file ({other:?})",
                        path.as_internal_file_string()
                    )));
                }
            });
        }
        Ok(sides)
    }

    /// The root commit every history starts from.
    pub fn root_commit_id(&self) -> String {
        to_hex(self.loader.store().root_commit_id())
    }

    /// Size and shape of the store on disk, for measuring growth.
    pub fn stats(&self) -> Result<StoreStats> {
        fn walk(dir: &Path, f: &mut impl FnMut(&Path, &std::fs::Metadata)) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if meta.is_dir() {
                    walk(&entry.path(), f);
                } else {
                    f(&entry.path(), &meta);
                }
            }
        }
        let mut stats = StoreStats::default();
        walk(&self.root, &mut |_, meta| {
            stats.files += 1;
            stats.bytes += meta.len();
        });
        walk(&self.git_dir().join("refs"), &mut |_, _| stats.git_refs += 1);
        if let Ok(packed) = std::fs::read_to_string(self.git_dir().join("packed-refs")) {
            stats.git_refs += packed.lines().filter(|l| !l.starts_with('#') && !l.starts_with('^')).count() as u64;
        }
        walk(&self.git_dir().join("objects"), &mut |p, _| {
            let in_pack = p.parent().is_some_and(|d| d.ends_with("pack"));
            if in_pack {
                stats.git_pack_files += 1;
            } else if p.parent().and_then(|d| d.file_name()).is_some_and(|n| n.len() == 2) {
                stats.git_loose_objects += 1;
            }
        });
        walk(&self.root.join("repo/op_store"), &mut |_, _| stats.op_store_files += 1);
        Ok(stats)
    }

    // ---- operation log ----

    /// The operation log, newest first.
    pub fn oplog(&self, limit: usize) -> Result<Vec<OpInfo>> {
        let repo = self.head()?;
        let mut walk = Box::pin(jj_lib::op_walk::walk_ancestors(std::slice::from_ref(repo.operation())));
        let mut out = vec![];
        while out.len() < limit {
            let Some(op) = block_on(walk.next()) else { break };
            let op = op.ctx("walking the operation log")?;
            let meta = op.metadata();
            out.push(OpInfo {
                id: op.id().hex(),
                parent_ids: op.parent_ids().iter().map(|id| id.hex()).collect(),
                description: meta.description.clone(),
                is_snapshot: meta.is_snapshot,
                attributes: meta.attributes.clone(),
            });
        }
        Ok(out)
    }

    /// Ids of the operations jj sees as heads: always the one `HEAD` names.
    pub fn op_heads(&self) -> Result<Vec<String>> {
        let heads = block_on(self.loader.op_heads_store().get_op_heads()).ctx("reading operation heads")?;
        Ok(heads.iter().map(|id| id.hex()).collect())
    }

    /// The commit ids of every visible head (newest work of every line).
    pub fn visible_heads(&self) -> Result<Vec<String>> {
        let repo = self.head()?;
        let mut heads: Vec<String> = repo.view().heads().iter().map(to_hex).collect();
        heads.sort();
        Ok(heads)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::op_context::{self, OperationContext};

    fn store() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        let opts = StoreOptions {
            identity: Identity { name: "T".into(), email: "t@example.com".into() },
            fixed_time: Some("2026-01-02T03:04:05Z".into()),
            id_seed: Some(3),
            keep: Default::default(),
            signer: None,
            network: Network::isolated(),
        };
        let repo = Repo::init(&dir.path().join("store"), BackendKind::Git, &opts).unwrap();
        (dir, repo)
    }

    fn prov() -> Provenance {
        [("loom-vcs.via".to_string(), "test".to_string())].into()
    }

    /// A transaction built on an operation that is no longer the head would drop what came after it.
    #[test]
    fn a_transaction_not_started_from_the_head_is_refused_and_nothing_is_published() {
        let (_dir, store) = store();
        let p = prov();
        let a = store.write_change(&Rev::Commit(&store.root_commit_id()), &[("f", Some(b"a"))], "a", &p).unwrap();
        let stale = store.head().unwrap();
        store.write_change(&Rev::Commit(&a.commit_id), &[("g", Some(b"b"))], "b", &p).unwrap();
        let head = store.store.head().unwrap();
        let writer = store.write(&p).unwrap();
        let mut tx = stale.start_transaction();
        let a_commit = store.resolve(&stale, &Rev::Change(&a.change_id)).unwrap();
        let builder = block_on(tx.repo_mut().rewrite_commit(&a_commit)).set_description("a2").detach();
        block_on(write_unique(tx.repo_mut(), builder)).unwrap();
        let err = writer.commit(tx, "rewrite a").unwrap_err();
        assert!(matches!(err, Error::Bug(_)), "{err}");
        assert_eq!(store.store.head().unwrap(), head, "nothing published");
        store.write_change(&Rev::Commit(&a.commit_id), &[("h", Some(b"c"))], "c", &p).unwrap();
    }

    /// Heads left in jj's directory, by an older build or a hand, are not the store's: reads load `HEAD` and publish
    /// nothing.
    #[test]
    fn operation_heads_left_on_disk_change_nothing() {
        let (_dir, store) = store();
        let p = prov();
        let a = store.write_change(&Rev::Commit(&store.root_commit_id()), &[("f", Some(b"a"))], "a", &p).unwrap();
        let first = store.oplog(10).unwrap().last().unwrap().id.clone();
        store.write_change(&Rev::Commit(&a.commit_id), &[("g", Some(b"b"))], "b", &p).unwrap();
        let head = store.store.head().unwrap();
        let heads = store.root().join(store_git::REPO_DIR).join("op_heads/heads");
        std::fs::create_dir_all(&heads).unwrap();
        for op in [first, "ab".repeat(64)] {
            std::fs::write(heads.join(op), "").unwrap();
        }
        assert_eq!(store.op_heads().unwrap(), vec![head.op.hex()]);
        store.show(&Rev::Change(&a.change_id)).unwrap();
        assert_eq!(store.store.head().unwrap(), head, "a read published nothing");
    }

    /// A commit under a tag is immutable whether git names the tag (`refs/tags/..`) or the store does (a local tag):
    /// rewriting or hiding it is refused, and nothing is published.
    #[test]
    fn a_commit_under_a_git_tag_or_a_local_tag_is_immutable() {
        for git_tag in [true, false] {
            let (_dir, store) = store();
            let p = prov();
            let root = store.root_commit_id();
            let a = store.write_change(&Rev::Commit(&root), &[("f", Some(b"a"))], "a", &p).unwrap();
            let b = store.write_change(&Rev::Commit(&a.commit_id), &[("g", Some(b"b"))], "b", &p).unwrap();
            let writer = store.write(&p).unwrap();
            let mut tx = writer.head.start_transaction();
            let target = jj_lib::op_store::RefTarget::normal(CommitId::try_from_hex(&b.commit_id).unwrap());
            match git_tag {
                true => tx.repo_mut().set_git_ref_target(jj_lib::ref_name::GitRefName::new("refs/tags/v1"), target),
                false => tx.repo_mut().set_local_tag_target(RefName::new("v1"), target),
            }
            writer.commit(tx, "tag").unwrap();
            let head = store.store.head().unwrap();

            let moved = store.rebase(&Rev::Change(&b.change_id), &Rev::Commit(&root), &p);
            assert!(matches!(moved, Err(Error::Immutable(_))), "git tag {git_tag}: {moved:?}");
            let hidden = store.abandon(&Rev::Change(&a.change_id), &p);
            assert!(matches!(hidden, Err(Error::Immutable(_))), "git tag {git_tag}: {hidden:?}");
            assert_eq!(store.store.head().unwrap(), head, "nothing published");
        }
    }

    /// An operation becomes current only through `HEAD`: jj's own publish is refused.
    #[test]
    fn a_stray_publish_of_an_operation_fails_publishes_nothing_and_a_full_check_lists_it() {
        let (_dir, store) = store();
        let head = store.store.head().unwrap();
        let repo = store.head().unwrap();
        let _context = op_context::enter(OperationContext { attributes: prov() });
        let mut tx = repo.start_transaction();
        let tree = block_on(repo.store().root_commit()).tree();
        let builder = tx.repo_mut().new_commit(vec![repo.store().root_commit_id().clone()], tree).detach();
        block_on(write_unique(tx.repo_mut(), builder)).unwrap();
        let operation = block_on(tx.write("stray")).unwrap();
        let stray = operation.operation().id().hex();
        assert!(block_on(operation.publish()).is_err());
        assert_eq!(store.store.head().unwrap(), head);
        assert_eq!(store.op_heads().unwrap(), vec![head.op.hex()]);
        let full = store.fsck(FsckDepth::Full).unwrap();
        assert_eq!((full.unnamed_operations, full.problems), (vec![stray], vec![]));
        assert!(store.fsck(FsckDepth::Sample).unwrap().unnamed_operations.is_empty(), "a sample lists none");
    }

    #[test]
    fn the_consistency_check_covers_commits_only_an_operation_names_as_predecessors() {
        let (_dir, store) = store();
        let p = prov();
        let repo = store.head().unwrap();
        let middle = {
            let writer = store.write(&p).unwrap();
            // Written and rewritten twice within one transaction: the middle commit is in no view.
            let mut tx = repo.start_transaction();
            let tree = block_on(repo.store().root_commit()).tree();
            let root = repo.store().root_commit_id().clone();
            let first = tx.repo_mut().new_commit(vec![root], tree).set_description("1").detach();
            let first = block_on(write_unique(tx.repo_mut(), first)).unwrap();
            let middle = block_on(tx.repo_mut().rewrite_commit(&first)).set_description("2").detach();
            let middle = block_on(write_unique(tx.repo_mut(), middle)).unwrap();
            let last = block_on(tx.repo_mut().rewrite_commit(&middle)).set_description("3").detach();
            block_on(write_unique(tx.repo_mut(), last)).unwrap();
            writer.commit(tx, "write three times").unwrap();
            middle.id().hex()
        };
        let report = store.fsck(FsckDepth::Full).unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        crate::git_cmd::run(&store.git_dir(), ["update-ref", "-d", &format!("refs/jj/keep/{middle}")]).unwrap();
        let report = store.fsck(FsckDepth::Full).unwrap();
        assert!(report.problems.iter().any(|p| p.contains(&middle)), "{:?}", report.problems);
    }

    fn files(root: &Path, dirs: &[&str]) -> usize {
        dirs.iter().map(|dir| std::fs::read_dir(root.join(store_git::REPO_DIR).join(dir)).unwrap().count()).sum()
    }

    /// Rewrites `commit` with `description` in `tx`, as a describe does.
    fn describe(tx: &mut Transaction, commit: &Commit, description: &str) -> Commit {
        let builder = block_on(tx.repo_mut().rewrite_commit(commit)).set_description(description).detach();
        block_on(write_unique(tx.repo_mut(), builder)).unwrap()
    }

    /// A write the publisher refuses leaves no trace: no operation, view or index file, and no keep ref for the commits
    /// it wrote. One of them written again by a later write is kept by that write's ref through git's gc.
    #[test]
    fn a_refused_write_leaves_no_file_or_keep_ref_and_its_commit_written_again_outlives_gc() {
        let (dir, store) = store();
        let p = prov();
        let ours = store.write_change(&Rev::Commit(&store.root_commit_id()), &[("o", Some(b"o"))], "o", &p).unwrap();
        let theirs = loom_vcs_fixtures::git::Repo::init(&dir.path().join("theirs"));
        theirs.commit(&[("t", "t")], "theirs");
        let theirs = store.import_git_ref(&theirs.path, "refs/heads/main", "theirs", &p).unwrap();
        let jj_files = ["op_store/operations", "op_store/views", "index/op_links", "index/segments"];
        let (written, refs) = (files(store.root(), &jj_files), store.keep_ref_count().unwrap());

        let writer = store.write(&p).unwrap();
        let mut tx = writer.head.start_transaction();
        let again = describe(&mut tx, &store.resolve(&writer.head, &Rev::Change(&ours.change_id)).unwrap(), "o2");
        describe(&mut tx, &store.resolve(&writer.head, &Rev::Change(&theirs.change_id)).unwrap(), "rewritten");
        assert!(matches!(writer.commit(tx, "refused"), Err(Error::Immutable(_))));
        assert_eq!(files(store.root(), &jj_files), written, "no operation, view or index file");

        let writer = store.write(&p).unwrap();
        let mut tx = writer.head.start_transaction();
        let commit = store.resolve(&writer.head, &Rev::Change(&ours.change_id)).unwrap();
        assert_eq!(describe(&mut tx, &commit, "o2").id(), again.id(), "the same commit, written again");
        writer.commit(tx, "describe").unwrap();
        assert_eq!(store.keep_ref_count().unwrap(), refs + 1, "a ref for the commit written again, none for theirs");
        crate::git_cmd::run(&store.git_dir(), ["gc", "--prune=now", "--quiet"]).unwrap();
        assert_eq!(store.show(&Rev::Change(&ours.change_id)).unwrap().description, "o2");
        assert!(store.fsck(FsckDepth::Full).unwrap().problems.is_empty());
    }

    /// `n` commits, each on the one before, the first on `parent`.
    fn chain(tx: &mut Transaction, mut parent: Commit, n: usize, name: &str) -> Vec<Commit> {
        (0..n)
            .map(|i| {
                let builder = tx
                    .repo_mut()
                    .new_commit(vec![parent.id().clone()], parent.tree())
                    .set_description(format!("{name} {i}"))
                    .detach();
                parent = block_on(write_unique(tx.repo_mut(), builder)).unwrap();
                parent.clone()
            })
            .collect()
    }

    /// The check walks what a write shows and what it hides, and nothing under them: a restack of a thousand
    /// descendants on a trunk 2,000 commits deep, under a hundred tags, ten branches of someone else's and twenty this
    /// store pushed, walks the 1,001 commits it writes and the 1,001 it hides. The times are printed: the restack
    /// itself costs about 5 ms a descendant, and the check a small part of it.
    #[test]
    fn checking_a_restack_walks_only_what_it_shows_and_hides_however_deep_trunk_and_its_refs_are() {
        const TRUNK: usize = 2_000;
        const STACK: usize = 1_001;
        let (_dir, store) = store();
        let p = prov();
        let normal = |commit: &Commit| jj_lib::op_store::RefTarget::normal(commit.id().clone());
        let git_ref = |name: &str| jj_lib::ref_name::GitRefName::new(name).to_owned();
        let writer = store.write(&p).unwrap();
        let mut tx = writer.head.start_transaction();
        let trunk = chain(&mut tx, block_on(writer.head.store().root_commit()), TRUNK, "trunk");
        let tip = trunk.last().unwrap().clone();
        let stack = chain(&mut tx, tip.clone(), STACK, "stack");
        tx.repo_mut().set_git_ref_target(&git_ref("refs/remotes/origin/main"), normal(&tip));
        for i in 0..100 {
            tx.repo_mut().set_git_ref_target(&git_ref(&format!("refs/tags/v{i}")), normal(&trunk[i * 20]));
        }
        for i in 0..10 {
            tx.repo_mut().set_git_ref_target(&git_ref(&format!("refs/remotes/origin/b{i}")), normal(&trunk[i * 200]));
        }
        let mut pushed = vec![];
        for i in 0..20 {
            let mine = chain(&mut tx, tip.clone(), 1, &format!("mine {i}")).remove(0);
            tx.repo_mut().set_git_ref_target(&git_ref(&format!("refs/remotes/origin/mine-{i}")), normal(&mine));
            pushed.push((format!("refs/loom-vcs/pushes/origin/mine-{i}/sent"), mine.id().hex()));
        }
        writer.commit(tx, "trunk, its refs and a stack").unwrap();
        store.store.set_refs(&pushed).unwrap();

        let head = store.head().unwrap();
        let immutable = invariants::Immutable::of(head.as_ref(), &store.store).unwrap();
        assert!(immutable.contains(trunk[0].id()).unwrap(), "trunk is under its roots");
        assert!(!immutable.contains(stack[0].id()).unwrap(), "the stack is ours to rewrite");

        let started = std::time::Instant::now();
        let writer = store.write(&p).unwrap();
        let mut tx = writer.head.start_transaction();
        describe(&mut tx, &stack[0], "the bottom again");
        block_on(tx.repo_mut().rebase_descendants()).unwrap();
        let restack = started.elapsed();
        let checking = std::time::Instant::now();
        let walked = invariants::check(&writer.head, tx.repo(), &store.store).unwrap();
        let check = checking.elapsed();
        let committing = std::time::Instant::now();
        writer.commit(tx, "restack").unwrap();
        eprintln!(
            "restack of {} descendants: {restack:?}; the check: {check:?}; the commit, its own check among it: {:?}",
            STACK - 1,
            committing.elapsed()
        );
        assert_eq!(walked, invariants::Walked { shown: STACK, hidden: STACK });
    }
}
