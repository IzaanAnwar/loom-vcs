//! The model over any store: changes, working copies, snapshots, rebase, conflicts as data and the operation log.
//! Everything outside the engine sees only the types declared here.

mod nested;
pub(crate) mod settings;
pub(crate) mod signing;
mod working_copy;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt as _;
use jj_lib::backend::{ChangeId, CommitId, MillisSinceEpoch, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::commit_builder::DetachedCommitBuilder;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::matchers::{EverythingMatcher, NothingMatcher};
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::OperationId;
use jj_lib::operation::Operation;
use jj_lib::ref_name::{GitRefNameBuf, RefName, WorkspaceNameBuf};
use jj_lib::repo::{MutableRepo, ReadonlyRepo, Repo as _, RepoLoader};
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset::RevsetExpression;
use jj_lib::rewrite::{CommitRewriter, RewriteRefsOptions};
use jj_lib::settings::SignBehavior;
use jj_lib::settings::UserSettings;
use jj_lib::signing::{Signer, SigningBackend};
use jj_lib::transaction::Transaction;
use jj_lib::working_copy::{SnapshotOptions, WorkingCopyFactory as _};

pub use self::settings::{Identity, StoreOptions};
pub use self::signing::{SignCallback, SignFn};
use self::working_copy::LoomWorkingCopyFactory;
use super::op_context::{self, ContextGuard, OperationContext};
use super::store::{BackendKind, FsckDepth, FsckReport, Store};
use super::store_git::{self, FoldReport, GitStore, RecoveryReport};
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;

/// In a working copy's state directory: the canonical path of the directory the state belongs to.
const WC_PATH_FILE: &str = "loom-wc-path";
/// In a working copy's state directory: present once the state and the files were written in full.
const WC_READY_FILE: &str = "loom-wc-ready";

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
    /// True when the working copy's change had moved (rebase, undo) and its files were brought up to date.
    pub updated_files: bool,
    /// Directories holding their own repository. Their files are not part of the change (as in git), and are
    /// saved in a hidden backup commit (`nested_backup`).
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

/// The commit store under a repository, by kind, for the few operations that differ between stores.
#[derive(Clone, Debug)]
pub(crate) enum StoreImpl {
    Git(Arc<GitStore>),
}

impl StoreImpl {
    pub(crate) fn as_store(&self) -> &dyn Store {
        match self {
            StoreImpl::Git(s) => s.as_ref(),
        }
    }
}

/// One repository's history on this device: a store plus the model operations on it.
pub struct Repo {
    root: PathBuf,
    settings: UserSettings,
    store: StoreImpl,
    loader: RepoLoader,
    /// Whether the person's signing callback is set: then sealed changes are signed.
    signs: bool,
}

pub(crate) fn block_on<F: std::future::Future>(f: F) -> F::Output {
    pollster::block_on(f)
}

/// Restacks the descendants of `roots` (commits this transaction rewrote) onto their new parents, each signed as
/// `sign` decides from the commit it replaces.
async fn restack(
    mut_repo: &mut MutableRepo,
    roots: Vec<CommitId>,
    sign: impl Fn(&Commit) -> SignBehavior,
) -> jj_lib::backend::BackendResult<()> {
    mut_repo
        .transform_descendants(roots, async |rewriter| {
            if rewriter.parents_changed() {
                let behavior = sign(rewriter.old_commit());
                rewriter.rebase().await?.set_sign_behavior(behavior).write().await?;
            }
            Ok(())
        })
        .await
}

/// Writes a new commit and makes it visible, never reusing an existing commit id. A change rewritten back to an
/// exact earlier state within the same second (agents revert edits fast) hashes to a commit that already exists,
/// which jj refuses to record as new; the committer time moves forward a second at a time until the id is new.
async fn write_unique(
    mut_repo: &mut MutableRepo,
    mut builder: DetachedCommitBuilder,
) -> jj_lib::backend::BackendResult<Commit> {
    loop {
        let candidate = builder.write_hidden().await?;
        let exists = mut_repo
            .index()
            .has_id(candidate.id())
            .await
            .map_err(|err| jj_lib::backend::BackendError::Other(err.into()))?;
        if !exists {
            return builder.attach(mut_repo).write().await;
        }
        let mut committer = builder.committer().clone();
        committer.timestamp.timestamp = MillisSinceEpoch(committer.timestamp.timestamp.0 + 1000);
        builder.set_committer(committer);
    }
}

pub(crate) fn to_hex(id: &CommitId) -> String {
    id.hex()
}

impl Repo {
    /// Creates a new store in `root`, which must not exist yet.
    pub fn init(root: &Path, kind: BackendKind, opts: &StoreOptions) -> Result<Self> {
        if root.exists() {
            return Err(Error::Refused(format!("{} already exists", root.display())));
        }
        std::fs::create_dir_all(root.join("wc")).map_err(Error::io(root.display()))?;
        let settings = settings::user_settings(opts)?;
        match kind {
            BackendKind::Git => GitStore::init(root, &settings)?,
        }
        kill_point("store.init.after");
        Self::open(root, opts)
    }

    /// Opens an existing store.
    pub fn open(root: &Path, opts: &StoreOptions) -> Result<Self> {
        let settings = settings::user_settings(opts)?;
        let store = match store_git::recorded_backend(root)?.as_str() {
            "git" => StoreImpl::Git(Arc::new(GitStore::open(root, &settings, opts.keep)?)),
            other => {
                return Err(Error::Refused(format!(
                    "{} uses the commit store {other:?}, which this build does not include",
                    root.display()
                )));
            }
        };
        let s = store.as_store();
        let jj_store = jj_lib::store::Store::new(
            s.backend(),
            Signer::new(
                opts.signer.clone().map(|f| Box::new(signing::LoomSigner::new(f)) as Box<dyn SigningBackend>),
                vec![],
            ),
            settings.merge_options().ctx("reading merge options")?,
        );
        let loader = RepoLoader::new(
            settings.clone(),
            jj_store,
            s.workspace_store(),
            s.op_store(),
            s.op_heads_store(),
            s.index_store(),
            s.submodule_store(),
        );
        Ok(Self { root: root.to_path_buf(), settings, store, loader, signs: opts.signer.is_some() })
    }

    pub fn kind(&self) -> BackendKind {
        self.store.as_store().kind()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The bare git repository of the store.
    pub fn git_dir(&self) -> PathBuf {
        self.store.as_store().git_dir().to_path_buf()
    }

    pub(crate) fn store_impl(&self) -> &StoreImpl {
        &self.store
    }

    pub(in crate::engine) fn head(&self) -> Result<Arc<ReadonlyRepo>> {
        // Loading merges divergent operation heads, which can restack commits. A caller that only reads has set no
        // context, so the merge gets its own and its commits still record who wrote them.
        let _reconcile = op_context::current().is_none().then(|| {
            op_context::enter(OperationContext {
                attributes: [("loom.via".to_string(), "reconcile".to_string())].into(),
            })
        });
        block_on(self.loader.load_at_head(None)).ctx("loading the store")
    }

    /// Writes and publishes a transaction with its provenance.
    pub(in crate::engine) fn commit(
        &self,
        mut tx: Transaction,
        description: &str,
        provenance: &Provenance,
    ) -> Result<Arc<ReadonlyRepo>> {
        for (k, v) in provenance {
            tx.set_attribute(k.clone(), v.clone());
        }
        block_on(tx.repo_mut().rebase_descendants()).ctx("rebasing descendants")?;
        kill_point("tx.write.before");
        let unpublished = block_on(tx.write(description)).ctx("writing the operation")?;
        kill_point("tx.publish.before");
        let repo = block_on(unpublished.publish()).ctx("publishing the operation")?;
        kill_point("tx.publish.after");
        match &self.store {
            StoreImpl::Git(store) => store.after_publish(),
        }
        Ok(repo)
    }

    /// Sets the operation context for the rest of a call, so every commit the call writes, including commits jj
    /// restacks on its own, records this provenance.
    pub(in crate::engine) fn enter(&self, provenance: &Provenance) -> ContextGuard {
        op_context::enter(OperationContext { attributes: provenance.clone() })
    }

    fn git_store(&self, what: &str) -> Result<&GitStore> {
        let _ = what;
        match &self.store {
            StoreImpl::Git(store) => Ok(store),
        }
    }

    /// The provenance recorded when a revision's commit was written (empty for commits imported from git).
    pub fn provenance(&self, rev: &Rev<'_>) -> Result<Provenance> {
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        self.store.as_store().provenance(commit.id())
    }

    /// Checks the store's consistency; an empty `problems` list means it is consistent.
    pub fn fsck(&self, depth: FsckDepth) -> Result<FsckReport> {
        let report = self.store.as_store().fsck(depth)?;
        if depth == FsckDepth::Reindex {
            // Rebuilt now, so a rebuild error is reported here and the next caller does not pay for it.
            self.head()?;
        }
        Ok(report)
    }

    /// Recovery for the store's owner when it starts: torn tails and locks left by dead processes are set aside.
    pub fn recover(&self) -> Result<RecoveryReport> {
        self.git_store("recovery")?.recover()
    }

    /// Folds keep refs past the bound into the archive chain and packs loose objects. Nothing is pruned.
    pub fn maintain(&self) -> Result<FoldReport> {
        self.git_store("maintenance")?.maintain()
    }

    /// Folds every keep ref into the archive chain now.
    pub fn fold_keep_refs(&self) -> Result<FoldReport> {
        self.git_store("folding keep refs")?.fold_keep_refs()
    }

    /// The number of keep refs (one per commit written since the last fold).
    pub fn keep_ref_count(&self) -> Result<usize> {
        self.git_store("keep refs")?.keep_ref_count()
    }

    /// The last error from maintenance run after an operation, if the last run failed.
    pub fn maintenance_error(&self) -> Option<String> {
        match &self.store {
            StoreImpl::Git(store) => store.maintenance_error(),
        }
    }

    pub(in crate::engine) fn resolve(&self, repo: &ReadonlyRepo, rev: &Rev<'_>) -> Result<Commit> {
        let store = repo.store();
        let id = match rev {
            Rev::Commit(hex) => {
                let id = CommitId::try_from_hex(hex).ok_or_else(|| Error::NotFound(format!("commit {hex}")))?;
                // The bridge also holds commits the engine never took in (a refused import keeps its objects); their
                // trees may be ones jj cannot read, so only commits in the engine's history resolve.
                if !block_on(repo.index().has_id(&id)).ctx("looking up a commit")? {
                    return Err(Error::NotFound(format!("commit {hex} is not in this store's history")));
                }
                id
            }
            Rev::Change(letters) => {
                let change = ChangeId::try_from_reverse_hex(letters)
                    .ok_or_else(|| Error::NotFound(format!("change {letters}")))?;
                let targets = block_on(repo.resolve_change_id(&change)).ctx("looking up a change")?;
                let visible: Vec<CommitId> =
                    targets.iter().flat_map(|t| t.visible_with_offsets().map(|(_, id)| id.clone())).collect();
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
        let targets = block_on(repo.resolve_change_id(&change)).ctx("looking up a change")?;
        let mut ids: Vec<String> =
            targets.iter().flat_map(|t| t.visible_with_offsets().map(|(_, id)| to_hex(id))).collect();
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

    /// The state directory of working copy `name`, `<store>/wc/<name>`. The name must be one plain path component,
    /// so it can never name a directory outside `wc/`.
    fn wc_state_path(&self, name: &str) -> Result<PathBuf> {
        let plain = !name.is_empty()
            && name.len() <= 128
            && name != "."
            && name != ".."
            && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
        if !plain {
            return Err(Error::Refused(format!(
                "{name:?} is not a working-copy name: use letters, digits, '-', '_' and '.' only"
            )));
        }
        Ok(self.root.join("wc").join(name))
    }

    /// Binds a working copy's state to the directory it was made in, so its state is never applied to another
    /// directory's files. Binding again to the same directory is a no-op.
    fn bind_wc_path(state: &Path, path: &Path) -> Result<()> {
        let canonical = path.canonicalize().map_err(Error::io(path.display()))?;
        let file = state.join(WC_PATH_FILE);
        match std::fs::read(&file) {
            Ok(bound) if bound == canonical.as_os_str().as_encoded_bytes() => Ok(()),
            Ok(_) => Err(Error::Refused(format!(
                "working copy state {} belongs to another directory than {}",
                state.display(),
                path.display()
            ))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::write(&file, canonical.as_os_str().as_encoded_bytes()).map_err(Error::io(file.display()))
            }
            Err(e) => Err(Error::io(file.display())(e)),
        }
    }

    /// Refuses a working-copy directory other than the one the state was made for.
    fn check_wc_path(state: &Path, path: &Path) -> Result<()> {
        let canonical = path.canonicalize().map_err(Error::io(path.display()))?;
        let file = state.join(WC_PATH_FILE);
        let bound = std::fs::read(&file).map_err(Error::io(file.display()))?;
        if bound != canonical.as_os_str().as_encoded_bytes() {
            return Err(Error::Refused(format!(
                "{} is not the directory of this working copy ({})",
                path.display(),
                String::from_utf8_lossy(&bound)
            )));
        }
        Ok(())
    }

    /// Makes a new working copy `name` at `path` (an existing empty directory or a seed clone), editing a new change
    /// on top of `parent` (the root commit when `None`).
    pub fn add_working_copy(
        &self,
        name: &str,
        path: &Path,
        parent: Option<&Rev<'_>>,
        provenance: &Provenance,
    ) -> Result<ChangeInfo> {
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let parent = match parent {
            Some(rev) => self.resolve(&repo, rev)?,
            None => block_on(repo.store().root_commit()),
        };
        self.create_working_copy(name, path, provenance, &format!("add working copy {name}"), |mut_repo, ws| {
            block_on(mut_repo.check_out(ws, &parent)).ctx("starting the working copy's change")
        })
    }

    /// Makes a working copy `name` at `path` that edits the existing change `rev` (to rebuild a deleted working copy
    /// or resume on another device). The directory's files are written from the change.
    pub fn edit_working_copy(
        &self,
        name: &str,
        path: &Path,
        rev: &Rev<'_>,
        provenance: &Provenance,
    ) -> Result<ChangeInfo> {
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        self.create_working_copy(name, path, provenance, &format!("open working copy {name}"), |mut_repo, ws| {
            block_on(mut_repo.edit(ws, &commit)).ctx("opening the change for editing")?;
            Ok(commit.clone())
        })
    }

    /// Registers working copy `name` with the change `register` gives it, then writes its state and its files.
    /// A crash at any step can be resumed by calling again with the same name and directory: the state directory and
    /// its binding to `path` come first, and a name registered by an earlier attempt whose state was never finished
    /// is finished here with the change it was registered with, not registered twice.
    fn create_working_copy(
        &self,
        name: &str,
        path: &Path,
        provenance: &Provenance,
        description: &str,
        register: impl FnOnce(&mut MutableRepo, WorkspaceNameBuf) -> Result<Commit>,
    ) -> Result<ChangeInfo> {
        let state = self.wc_state_path(name)?;
        if state.join(WC_READY_FILE).exists() {
            return Err(Error::Refused(format!("working copy {name} already exists")));
        }
        std::fs::create_dir_all(&state).map_err(Error::io(state.display()))?;
        Self::bind_wc_path(&state, path)?;
        let ws = WorkspaceNameBuf::from(name);
        let repo = self.head()?;
        let (repo, wc_commit) = match repo.view().get_wc_commit_id(&ws) {
            Some(id) => {
                let commit = repo.store().get_commit(id).ctx("reading the working copy's change")?;
                (repo, commit)
            }
            None => {
                let mut tx = repo.start_transaction();
                let commit = register(tx.repo_mut(), ws.clone())?;
                (self.commit(tx, description, provenance)?, commit)
            }
        };
        kill_point("wc.add.published");
        let wc = LoomWorkingCopyFactory
            .init_working_copy(
                repo.store().clone(),
                path.to_path_buf(),
                state.clone(),
                repo.op_id().clone(),
                ws,
                &self.settings,
            )
            .ctx("creating the working copy")?;
        let mut locked = block_on(wc.start_mutation()).ctx("locking the working copy")?;
        block_on(locked.check_out(&wc_commit)).ctx("writing the working copy's files")?;
        block_on(locked.finish(repo.op_id().clone())).ctx("saving the working copy state")?;
        let ready = state.join(WC_READY_FILE);
        std::fs::write(&ready, b"").map_err(Error::io(ready.display()))?;
        self.info(&wc_commit)
    }

    fn load_wc(&self, name: &str, path: &Path) -> Result<Box<dyn jj_lib::working_copy::WorkingCopy>> {
        let state = self.wc_state_path(name)?;
        Self::check_wc_path(&state, path)?;
        LoomWorkingCopyFactory
            .load_working_copy(self.loader.store().clone(), path.to_path_buf(), state, &self.settings)
            .ctx("loading the working copy")
    }

    fn snapshot_options() -> SnapshotOptions<'static> {
        SnapshotOptions {
            base_ignores: GitIgnoreFile::empty(),
            progress: None,
            start_tracking_matcher: &EverythingMatcher,
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: u64::MAX,
        }
    }

    /// Saves the working copy's files into its change, and brings its files up to date if the change moved since the
    /// last snapshot. Edits never get lost: unsaved edits made before the change moved are carried onto the moved
    /// change (conflicts recorded as data), and a working copy whose last operation was lost in a crash is recovered
    /// from its files.
    pub fn snapshot(&self, name: &str, path: &Path, provenance: &Provenance) -> Result<SnapshotOutcome> {
        let _context = self.enter(provenance);
        let ws = WorkspaceNameBuf::from(name);
        let repo = self.head()?;
        let current = self.resolve(&repo, &Rev::WorkingCopy(name))?;
        let wc = self.load_wc(name, path)?;
        let mut locked = block_on(wc.start_mutation()).ctx("locking the working copy")?;
        let opts = Self::snapshot_options();
        let old_op = locked.old_operation_id().clone();
        let base = match block_on(self.loader.load_operation(&old_op)) {
            Ok(op) => {
                let at_old = block_on(self.loader.load_at(&op)).ctx("loading the working copy's last operation")?;
                Some(self.resolve(&at_old, &Rev::WorkingCopy(name))?)
            }
            // The working copy's last operation never got published (a crash): its files are the truth.
            Err(_) => {
                block_on(locked.recover(&current)).ctx("recovering the working copy")?;
                None
            }
        };
        let old_tree = locked.old_tree().clone();
        let (disk_tree, _stats) = block_on(locked.snapshot(&opts)).ctx("snapshotting the working copy")?;
        kill_point("wc.snapshot.after");
        let moved = base.as_ref().is_some_and(|b| b.id() != current.id());
        let new_tree = if moved {
            let base_tree = base.as_ref().map(Commit::tree).unwrap_or(old_tree.clone());
            if disk_tree.tree_ids() == base_tree.tree_ids() {
                current.tree()
            } else {
                let merge = Merge::from_vec(vec![
                    (current.tree(), "current".to_string()),
                    (base_tree, "last snapshot".to_string()),
                    (disk_tree.clone(), "unsaved edits".to_string()),
                ]);
                block_on(MergedTree::merge(merge)).ctx("carrying unsaved edits onto the moved change")?
            }
        } else {
            disk_tree.clone()
        };
        let nested = nested::find(path)?;
        let mut target = current.clone();
        let mut tx = None;
        if new_tree.tree_ids() != current.tree().tree_ids() {
            let t = tx.get_or_insert_with(|| repo.start_transaction());
            // Snapshot commits are never signed: signing happens when a change is sealed.
            let builder = block_on(t.repo_mut().rewrite_commit(&current))
                .set_tree(new_tree)
                .set_sign_behavior(SignBehavior::Drop)
                .detach();
            target = block_on(write_unique(t.repo_mut(), builder)).ctx("writing the snapshot")?;
            // Descendants restacked onto a snapshot are not signed either: saving never waits on a signing key.
            block_on(restack(t.repo_mut(), vec![current.id().clone()], |_| SignBehavior::Drop))
                .ctx("restacking descendants")?;
        }
        if !nested.files.is_empty() {
            self.back_up_nested(&repo, &mut tx, name, &target, &nested)?;
        }
        let mut op_id = None;
        let repo = match tx {
            Some(mut t) => {
                t.set_is_snapshot(true);
                t.set_workspace_name(&ws);
                let repo = self.commit(t, &format!("snapshot working copy {name}"), provenance)?;
                op_id = Some(repo.op_id().hex());
                repo
            }
            None => repo,
        };
        let needs_files = target.tree().tree_ids() != disk_tree.tree_ids();
        if needs_files {
            block_on(locked.check_out(&target)).ctx("updating the working copy's files")?;
        } else if locked.old_tree().tree_ids() != target.tree().tree_ids() || moved {
            block_on(locked.reset(&target)).ctx("recording the working copy state")?;
        }
        block_on(locked.finish(repo.op_id().clone())).ctx("saving the working copy state")?;
        Ok(SnapshotOutcome {
            op_id,
            change: self.info(&target)?,
            updated_files: needs_files,
            nested_repos: nested.dirs,
        })
    }

    /// Records the files of nested repositories in a hidden commit on top of the change, unless the last backup
    /// already holds exactly these files.
    fn back_up_nested(
        &self,
        repo: &Arc<ReadonlyRepo>,
        tx: &mut Option<Transaction>,
        name: &str,
        on: &Commit,
        nested: &nested::NestedRepos,
    ) -> Result<()> {
        let mut builder = MergedTreeBuilder::new(on.tree());
        for file in &nested.files {
            let (path, value) = block_on(nested::tree_value(repo.store(), file))?;
            builder.set_or_remove(path, Some(value));
        }
        let tree = block_on(builder.write_tree()).ctx("writing the nested backup tree")?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom/nested/{name}"));
        let previous = repo.view().get_git_ref(&ref_name).as_normal().cloned();
        if let Some(previous) = previous {
            let previous = repo.store().get_commit(&previous).ctx("reading the last nested backup")?;
            if previous.tree().tree_ids() == tree.tree_ids() {
                return Ok(());
            }
        }
        let t = tx.get_or_insert_with(|| repo.start_transaction());
        let message = format!("loom vcs: files of nested repositories ({})", nested.dirs.join(", "));
        let backup = block_on(
            t.repo_mut().new_commit(vec![on.id().clone()], tree).set_description(message).detach().write_hidden(),
        )
        .ctx("writing the nested backup")?;
        block_on(t.repo_mut().index_commits(std::slice::from_ref(&backup))).ctx("indexing the nested backup")?;
        t.repo_mut().set_git_ref_target(&ref_name, jj_lib::op_store::RefTarget::normal(backup.id().clone()));
        Ok(())
    }

    /// Writes an archive commit for a working copy that is closing: a hidden commit on top of `parent` whose tree
    /// holds exactly `files` (the ignored files worth keeping, by path relative to the working copy). It is kept by
    /// the ref `refs/loom/archive/<name>` in the operation log, never shown as a head, and an earlier archive of the
    /// same working copy stays its second parent, so no archive is ever dropped.
    pub fn write_archive(
        &self,
        name: &str,
        parent: &Rev<'_>,
        files: &[ArchiveFile<'_>],
        provenance: &Provenance,
    ) -> Result<String> {
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let parent = self.resolve(&repo, parent)?;
        let empty = MergedTree::resolved(repo.store().clone(), repo.store().empty_tree_id().clone());
        let mut builder = MergedTreeBuilder::new(empty);
        for file in files {
            let path = RepoPathBuf::from_internal_string(file.path).ctx("parsing a path")?;
            let id = block_on(repo.store().write_file(&path, &mut futures::io::Cursor::new(file.bytes.to_vec())))
                .ctx("archiving a file")?;
            let value =
                TreeValue::File { id, executable: file.executable, copy_id: jj_lib::backend::CopyId::placeholder() };
            builder.set_or_remove(path, Some(value));
        }
        let tree = block_on(builder.write_tree()).ctx("writing the archive tree")?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom/archive/{name}"));
        let mut parents = vec![parent.id().clone()];
        if let Some(previous) = repo.view().get_git_ref(&ref_name).as_normal() {
            parents.push(previous.clone());
        }
        let mut tx = repo.start_transaction();
        let message = format!("loom vcs: archived files of working copy {name}");
        let builder = tx.repo_mut().new_commit(parents, tree).set_description(message).detach();
        let archive = block_on(builder.write_hidden()).ctx("writing the archive commit")?;
        block_on(tx.repo_mut().index_commits(std::slice::from_ref(&archive))).ctx("indexing the archive commit")?;
        tx.repo_mut().set_git_ref_target(&ref_name, jj_lib::op_store::RefTarget::normal(archive.id().clone()));
        self.commit(tx, &format!("archive working copy {name}"), provenance)?;
        Ok(to_hex(archive.id()))
    }

    /// The newest archive commit of a working copy, if it was archived.
    pub fn archive(&self, name: &str) -> Result<Option<String>> {
        let repo = self.head()?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom/archive/{name}"));
        Ok(repo.view().get_git_ref(&ref_name).as_normal().map(to_hex))
    }

    /// The hidden commit holding the files of nested repositories in a working copy, if any were found.
    pub fn nested_backup(&self, name: &str) -> Result<Option<String>> {
        let repo = self.head()?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom/nested/{name}"));
        Ok(repo.view().get_git_ref(&ref_name).as_normal().map(to_hex))
    }

    // ---- changes ----

    /// Sets the description (message) of the working copy's change.
    pub fn describe(&self, name: &str, message: &str, provenance: &Provenance) -> Result<ChangeInfo> {
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let commit = self.resolve(&repo, &Rev::WorkingCopy(name))?;
        let mut tx = repo.start_transaction();
        let behavior = if self.signs { SignBehavior::Own } else { SignBehavior::Drop };
        let builder = block_on(tx.repo_mut().rewrite_commit(&commit))
            .set_description(message)
            .set_sign_behavior(behavior)
            .detach();
        let new = block_on(write_unique(tx.repo_mut(), builder)).ctx("describing the change")?;
        self.commit(tx, &format!("describe change {}", commit.change_id().reverse_hex()), provenance)?;
        self.info(&new)
    }

    /// Starts a new, empty change on top of the working copy's change; the working copy edits it from now on.
    pub fn new_change(&self, name: &str, provenance: &Provenance) -> Result<ChangeInfo> {
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let commit = self.resolve(&repo, &Rev::WorkingCopy(name))?;
        let mut tx = repo.start_transaction();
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
        self.commit(tx, "new change", provenance)?;
        self.info(&new)
    }

    /// Signs a revision's commit as a store rewrite, for a commit that must be signed after it was made (protection
    /// turned on later). Its descendants are restacked onto the signed commit; those already signed stay signed.
    pub fn sign(&self, rev: &Rev<'_>, provenance: &Provenance) -> Result<ChangeInfo> {
        let _context = self.enter(provenance);
        if !self.signs {
            return Err(Error::Unavailable("signing needs a signing callback in the store options".into()));
        }
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        if commit.id() == repo.store().root_commit_id() {
            return Err(Error::Refused("the root commit cannot be signed".into()));
        }
        let mut tx = repo.start_transaction();
        let builder = block_on(tx.repo_mut().rewrite_commit(&commit)).set_sign_behavior(SignBehavior::Force).detach();
        let signed = block_on(write_unique(tx.repo_mut(), builder)).ctx("signing the commit")?;
        // A descendant keeps exactly the signing it had, whoever wrote it: jj's own rule would re-sign only the
        // person's commits and drop the signature of anyone else's.
        let keep_signed = |c: &Commit| {
            if c.store_commit().secure_sig.is_some() { SignBehavior::Force } else { SignBehavior::Drop }
        };
        block_on(restack(tx.repo_mut(), vec![commit.id().clone()], keep_signed)).ctx("restacking descendants")?;
        self.commit(tx, &format!("sign change {}", commit.change_id().reverse_hex()), provenance)?;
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
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let parent = self.resolve(&repo, parent)?;
        let mut builder = MergedTreeBuilder::new(parent.tree());
        for (path, content) in files {
            let path = RepoPathBuf::from_internal_string(*path).ctx("parsing a path")?;
            let value = match content {
                None => None,
                Some(bytes) => {
                    let id = block_on(repo.store().write_file(&path, &mut futures::io::Cursor::new(bytes.to_vec())))
                        .ctx("writing a file")?;
                    Some(TreeValue::File { id, executable: false, copy_id: jj_lib::backend::CopyId::placeholder() })
                }
            };
            builder.set_or_remove(path, value);
        }
        let tree = block_on(builder.write_tree()).ctx("writing a tree")?;
        let mut tx = repo.start_transaction();
        let builder = tx.repo_mut().new_commit(vec![parent.id().clone()], tree).set_description(message).detach();
        let commit = block_on(write_unique(tx.repo_mut(), builder)).ctx("writing a commit")?;
        self.commit(tx, message, provenance)?;
        self.info(&commit)
    }

    /// Points a local bookmark at a revision.
    pub fn set_bookmark(&self, bookmark: &str, rev: &Rev<'_>, provenance: &Provenance) -> Result<()> {
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(bookmark),
            jj_lib::op_store::RefTarget::normal(commit.id().clone()),
        );
        self.commit(tx, &format!("set bookmark {bookmark}"), provenance)?;
        Ok(())
    }

    /// Moves `source` and its descendants onto `dest`. Always finishes: conflicts are recorded on the changes.
    /// Returns every rebased change.
    pub fn rebase(&self, source: &Rev<'_>, dest: &Rev<'_>, provenance: &Provenance) -> Result<Vec<ChangeInfo>> {
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let source = self.resolve(&repo, source)?;
        let dest = self.resolve(&repo, dest)?;
        // A change cannot move onto itself or onto its own descendant: the history would loop.
        if block_on(repo.index().is_ancestor(source.id(), dest.id())).ctx("checking ancestry")? {
            return Err(Error::Refused(format!(
                "change {} cannot be moved onto {}: that is the change itself or one of its descendants",
                source.change_id().reverse_hex(),
                to_hex(dest.id())
            )));
        }
        let mut tx = repo.start_transaction();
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
        self.commit(
            tx,
            &format!("rebase change {} onto {}", source.change_id().reverse_hex(), to_hex(dest.id())),
            provenance,
        )?;
        // The commits this rebase wrote, not a lookup by change id: a divergent change has more than one.
        let mut out = rebased.iter().map(|c| self.info(c)).collect::<Result<Vec<_>>>()?;
        out.sort_by(|a, b| a.change_id.cmp(&b.change_id));
        Ok(out)
    }

    /// Resolves a conflicted path of a change by taking one side (0 = the first added side, as listed by the engine).
    pub fn resolve_take(&self, rev: &Rev<'_>, path: &str, side: usize, provenance: &Provenance) -> Result<ChangeInfo> {
        let _context = self.enter(provenance);
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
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
        let mut tx = repo.start_transaction();
        let builder = block_on(tx.repo_mut().rewrite_commit(&commit)).set_tree(new_tree).detach();
        let new = block_on(write_unique(tx.repo_mut(), builder)).ctx("resolving")?;
        self.commit(tx, "resolve conflict", provenance)?;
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

    fn load_op(&self, hex: &str) -> Result<Operation> {
        let id = OperationId::try_from_hex(hex).ok_or_else(|| Error::NotFound(format!("operation {hex}")))?;
        block_on(self.loader.load_operation(&id)).map_err(|_| Error::NotFound(format!("operation {hex}")))
    }

    /// Reverts one operation, keeping every operation after it. The working copies pick the result up at their next
    /// snapshot.
    pub fn undo(&self, op_hex: &str, provenance: &Provenance) -> Result<String> {
        let _context = self.enter(provenance);
        let bad = self.load_op(op_hex)?;
        let [parent_id] = bad.parent_ids() else {
            return Err(Error::Refused(format!(
                "operation {op_hex} merges operations; restore to an operation instead"
            )));
        };
        let parent = block_on(self.loader.load_operation(parent_id)).ctx("loading the operation's parent")?;
        let bad_repo = block_on(self.loader.load_at(&bad)).ctx("loading the undone operation")?;
        let parent_repo = block_on(self.loader.load_at(&parent)).ctx("loading the operation's parent")?;
        let repo = self.head()?;
        let mut tx = repo.start_transaction();
        block_on(tx.repo_mut().merge(&bad_repo, &parent_repo)).ctx("undoing the operation")?;
        let repo = self.commit(tx, &format!("undo operation {op_hex}"), provenance)?;
        Ok(repo.op_id().hex())
    }

    /// Returns the whole store (changes, bookmarks, working copies' changes) to how it was after `op_hex`, as a new
    /// operation. Nothing after it is lost: it stays in the operation log.
    pub fn restore(&self, op_hex: &str, provenance: &Provenance) -> Result<String> {
        let _context = self.enter(provenance);
        let op = self.load_op(op_hex)?;
        let view = block_on(op.view()).ctx("loading the operation's view")?;
        let repo = self.head()?;
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_view(view.store_view().clone());
        let repo = self.commit(tx, &format!("restore to operation {op_hex}"), provenance)?;
        Ok(repo.op_id().hex())
    }

    /// Ids of the current operation heads (more than one only after a crash or concurrent writers, until the next
    /// load merges them).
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

    fn store() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        let opts = StoreOptions {
            identity: Identity { name: "T".into(), email: "t@example.com".into() },
            fixed_time: Some("2026-01-02T03:04:05Z".into()),
            id_seed: Some(3),
            keep: Default::default(),
            signer: None,
        };
        let repo = Repo::init(&dir.path().join("store"), BackendKind::Git, &opts).unwrap();
        (dir, repo)
    }

    fn prov() -> Provenance {
        [("loom.via".to_string(), "test".to_string())].into()
    }

    #[test]
    fn a_read_that_merges_divergent_operations_can_restack_commits() {
        let (_dir, store) = store();
        let p = prov();
        let a = store.write_change(&Rev::Commit(&store.root_commit_id()), &[("f", Some(b"a"))], "a", &p).unwrap();
        let b = store.write_change(&Rev::Commit(&a.commit_id), &[("g", Some(b"b"))], "b", &p).unwrap();
        let base = store.head().unwrap();
        let c_change = {
            let _context = store.enter(&p);
            // One operation rewrites `a`; a sibling operation from the same starting point adds a child of `b`.
            let mut tx = base.start_transaction();
            let a_commit = store.resolve(&base, &Rev::Change(&a.change_id)).unwrap();
            let builder = block_on(tx.repo_mut().rewrite_commit(&a_commit)).set_description("a2").detach();
            block_on(write_unique(tx.repo_mut(), builder)).unwrap();
            store.commit(tx, "rewrite a", &p).unwrap();
            let mut tx = base.start_transaction();
            let b_commit = store.resolve(&base, &Rev::Change(&b.change_id)).unwrap();
            let builder =
                tx.repo_mut().new_commit(vec![b_commit.id().clone()], b_commit.tree()).set_description("c").detach();
            let c = block_on(write_unique(tx.repo_mut(), builder)).unwrap();
            store.commit(tx, "add c", &p).unwrap();
            c.change_id().reverse_hex()
        };
        assert_eq!(store.op_heads().unwrap().len(), 2);
        // No context here: the merge restacks `c` onto the rewritten `b` on its own.
        let c = store.show(&Rev::Change(&c_change)).unwrap();
        assert_ne!(c.parent_commit_ids, vec![b.commit_id.clone()], "restacked onto the rewritten b");
        assert_eq!(store.op_heads().unwrap().len(), 1);
    }

    #[test]
    fn the_consistency_check_covers_commits_only_an_operation_names_as_predecessors() {
        let (_dir, store) = store();
        let p = prov();
        let repo = store.head().unwrap();
        let middle = {
            let _context = store.enter(&p);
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
            store.commit(tx, "write three times", &p).unwrap();
            middle.id().hex()
        };
        let report = store.fsck(FsckDepth::Full).unwrap();
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        crate::git_cmd::run(&store.git_dir(), ["update-ref", "-d", &format!("refs/jj/keep/{middle}")]).unwrap();
        let report = store.fsck(FsckDepth::Full).unwrap();
        assert!(report.problems.iter().any(|p| p.contains(&middle)), "{:?}", report.problems);
    }
}
