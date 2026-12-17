//! The history engine: jj-lib embedded behind loom vcs's own types.
//!
//! A store lives in one directory that no agent can write:
//!
//! ```text
//! <store>/repo/     jj's stores: commits (store/), operations, operation heads, index
//! <store>/git/      a bare git repository: the commit store itself (git backend) or the export target (native)
//! <store>/wc/<wc>/  each working copy's state; the working copy's own tree holds nothing but files
//! ```
//!
//! Two commit stores are available behind the same API: jj's git backend, and loom vcs's native store with a git
//! bridge (`native`). Everything outside this module sees only the types declared here.

mod interop;
mod native;
mod nested;
mod op_heads;
mod settings;
mod working_copy;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt as _;
use jj_lib::backend::{ChangeId, CommitId, MillisSinceEpoch, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::commit_builder::DetachedCommitBuilder;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::default_submodule_store::DefaultSubmoduleStore;
use jj_lib::git_backend::{GitBackend, GitBackendSettings};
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
use jj_lib::settings::UserSettings;
use jj_lib::signing::Signer;
use jj_lib::simple_op_store::SimpleOpStore;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use jj_lib::store_factories::StoreFactories;
use jj_lib::store_factories::StoreInitializers;
use jj_lib::transaction::Transaction;
use jj_lib::working_copy::{SnapshotOptions, WorkingCopyFactory as _};

use self::native::NativeBackend;
use self::op_heads::LoomOpHeadsStore;
pub use self::settings::{Identity, StoreOptions};
use self::working_copy::LoomWorkingCopyFactory;
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;

/// Which commit store a store uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    /// jj's git backend: commits are git objects in `<store>/git`.
    Git,
    /// loom vcs's native store, with git as an import and export bridge.
    Native,
}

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

/// Size and shape of a store on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreStats {
    pub files: u64,
    pub bytes: u64,
    pub git_refs: u64,
    pub git_loose_objects: u64,
    pub git_pack_files: u64,
    pub op_store_files: u64,
    pub native_objects: Option<u64>,
}

/// Imported git objects the native store keeps byte for byte instead of re-encoding them (see
/// `Store::verbatim_git_objects`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerbatimObjects {
    /// The commit itself.
    pub commit: bool,
    /// Trees reachable from the commit's root tree.
    pub trees: usize,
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

pub struct Store {
    root: PathBuf,
    kind: BackendKind,
    settings: UserSettings,
    loader: RepoLoader,
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    pollster::block_on(f)
}

fn git_backend_settings(settings: &UserSettings) -> GitBackendSettings {
    GitBackendSettings {
        git_executable: PathBuf::from("git"),
        write_change_id_header: true,
        user_name: settings.user_name().to_string(),
        user_email: settings.user_email().to_string(),
    }
}

fn factories() -> StoreFactories {
    let mut f = StoreFactories::empty();
    f.add_backend(
        GitBackend::NAME,
        Box::new(|settings, path| {
            Ok(Box::new(
                GitBackend::load(&git_backend_settings(settings), path)
                    .map_err(|e| jj_lib::backend::BackendLoadError(e))?,
            ))
        }),
    );
    f.add_backend(NativeBackend::NAME, Box::new(|_, path| Ok(Box::new(NativeBackend::load(path)?))));
    f.add_workspace_store(
        SimpleWorkspaceStore::NAME,
        Box::new(|_, path| Ok(Box::new(SimpleWorkspaceStore::load(path)?))),
    );
    f.add_op_store(SimpleOpStore::NAME, Box::new(|_, path, root| Ok(Box::new(SimpleOpStore::load(path, root)))));
    f.add_op_heads_store(LoomOpHeadsStore::NAME, Box::new(|_, path| Ok(Box::new(LoomOpHeadsStore::load(path)))));
    f.add_index_store(DefaultIndexStore::NAME, Box::new(|_, path| Ok(Box::new(DefaultIndexStore::load(path)))));
    f.add_submodule_store(
        DefaultSubmoduleStore::NAME,
        Box::new(|_, path| Ok(Box::new(DefaultSubmoduleStore::load(path)))),
    );
    f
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

fn to_hex(id: &CommitId) -> String {
    id.hex()
}

impl Store {
    /// Creates a new store in `root`, which must not exist yet.
    pub fn init(root: &Path, kind: BackendKind, opts: &StoreOptions) -> Result<Self> {
        if root.exists() {
            return Err(Error::Refused(format!("{} already exists", root.display())));
        }
        let repo_dir = root.join("repo");
        let git_dir = root.join("git");
        std::fs::create_dir_all(&repo_dir).map_err(Error::io(repo_dir.display()))?;
        std::fs::create_dir_all(root.join("wc")).map_err(Error::io(root.display()))?;
        gix::init_bare(&git_dir).ctx("creating the store's git repository")?;
        let settings = settings::user_settings(opts)?;
        let git_dir_for_backend = git_dir.clone();
        let backend_init =
            move |s: &UserSettings,
                  store_path: &Path|
                  -> Result<Box<dyn jj_lib::backend::Backend>, jj_lib::backend::BackendInitError> {
                Ok(match kind {
                    BackendKind::Git => Box::new(
                        GitBackend::init_external(&git_backend_settings(s), store_path, &git_dir_for_backend)
                            .map_err(|e| jj_lib::backend::BackendInitError(e))?,
                    ),
                    BackendKind::Native => Box::new(NativeBackend::init(store_path)?),
                })
            };
        let init = StoreInitializers {
            backend: &backend_init,
            workspace_store: &|_, path| Ok(Box::new(SimpleWorkspaceStore::init(path)?)),
            op_store: &|_, path, root_data| Ok(Box::new(SimpleOpStore::init(path, root_data)?)),
            op_heads_store: &|_, path, root_op| {
                Ok(Box::new(
                    LoomOpHeadsStore::init(path, root_op).map_err(|e| jj_lib::backend::BackendInitError(e.into()))?,
                ))
            },
            index_store: &|_, path| {
                Ok(Box::new(DefaultIndexStore::init(path).map_err(|e| jj_lib::backend::BackendInitError(e.into()))?))
            },
            submodule_store: &|_, path| Ok(Box::new(DefaultSubmoduleStore::init(path))),
        };
        let repo =
            block_on(init.init_repo(&settings, &repo_dir, Signer::new(None, vec![]))).ctx("creating the store")?;
        Ok(Self { root: root.to_path_buf(), kind, settings, loader: repo.loader().clone() })
    }

    /// Opens an existing store.
    pub fn open(root: &Path, opts: &StoreOptions) -> Result<Self> {
        let settings = settings::user_settings(opts)?;
        let loader = factories().load_repo(&settings, &root.join("repo")).ctx("opening the store")?;
        let kind = match loader.store().backend().name() {
            NativeBackend::NAME => BackendKind::Native,
            _ => BackendKind::Git,
        };
        Ok(Self { root: root.to_path_buf(), kind, settings, loader })
    }

    pub fn kind(&self) -> BackendKind {
        self.kind
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The bare git repository of the store.
    pub fn git_dir(&self) -> PathBuf {
        self.root.join("git")
    }

    fn head(&self) -> Result<Arc<ReadonlyRepo>> {
        block_on(self.loader.load_at_head(None)).ctx("loading the store")
    }

    fn native(&self) -> Option<&NativeBackend> {
        self.loader.store().backend_impl::<NativeBackend>()
    }

    /// Writes and publishes a transaction with its provenance.
    fn commit(&self, mut tx: Transaction, description: &str, provenance: &Provenance) -> Result<Arc<ReadonlyRepo>> {
        for (k, v) in provenance {
            tx.set_attribute(k.clone(), v.clone());
        }
        block_on(tx.repo_mut().rebase_descendants()).ctx("rebasing descendants")?;
        kill_point("tx.write.before");
        let unpublished = block_on(tx.write(description)).ctx("writing the operation")?;
        if let Some(native) = self.native() {
            native.sync().ctx("syncing objects to disk")?;
        }
        kill_point("tx.publish.before");
        let repo = block_on(unpublished.publish()).ctx("publishing the operation")?;
        kill_point("tx.publish.after");
        Ok(repo)
    }

    fn resolve(&self, repo: &ReadonlyRepo, rev: &Rev<'_>) -> Result<Commit> {
        let store = repo.store();
        let id = match rev {
            Rev::Commit(hex) => CommitId::try_from_hex(hex).ok_or_else(|| Error::NotFound(format!("commit {hex}")))?,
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

    fn info(&self, commit: &Commit) -> Result<ChangeInfo> {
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

    /// For the native store: whether a commit, and how many trees under it, are kept as their original git bytes
    /// because re-encoding them from the engine's fields would not give the same git id. `None` for the git backend,
    /// whose objects always are the original git objects.
    pub fn verbatim_git_objects(&self, rev: &Rev<'_>) -> Result<Option<VerbatimObjects>> {
        let Some(native) = self.native() else { return Ok(None) };
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        let stored = native.read_stored_commit(commit.id()).ctx("reading a native commit")?;
        let mut trees = 0;
        let mut seen = std::collections::HashSet::new();
        let mut stack: Vec<jj_lib::backend::TreeId> = stored.commit.root_tree.iter().cloned().collect();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let tree = native.read_stored_tree(&id).ctx("reading a native tree")?;
            trees += usize::from(tree.git_raw.is_some());
            stack.extend(tree.tree.entries().filter_map(|e| match e.value() {
                TreeValue::Tree(sub) => Some(sub.clone()),
                _ => None,
            }));
        }
        Ok(Some(VerbatimObjects { commit: stored.git_raw.is_some(), trees }))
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

    fn wc_state_path(&self, name: &str) -> PathBuf {
        self.root.join("wc").join(name)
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
        let state = self.wc_state_path(name);
        std::fs::create_dir(&state).map_err(Error::io(state.display()))?;
        let repo = self.head()?;
        let parent = match parent {
            Some(rev) => self.resolve(&repo, rev)?,
            None => block_on(repo.store().root_commit()),
        };
        let ws = WorkspaceNameBuf::from(name);
        let mut tx = repo.start_transaction();
        let wc_commit =
            block_on(tx.repo_mut().check_out(ws.clone(), &parent)).ctx("starting the working copy's change")?;
        let repo = self.commit(tx, &format!("add working copy {name}"), provenance)?;
        let wc = LoomWorkingCopyFactory
            .init_working_copy(
                repo.store().clone(),
                path.to_path_buf(),
                state,
                repo.op_id().clone(),
                ws,
                &self.settings,
            )
            .ctx("creating the working copy")?;
        let mut locked = block_on(wc.start_mutation()).ctx("locking the working copy")?;
        block_on(locked.check_out(&wc_commit)).ctx("writing the working copy's files")?;
        block_on(locked.finish(repo.op_id().clone())).ctx("saving the working copy state")?;
        self.info(&wc_commit)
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
        let state = self.wc_state_path(name);
        std::fs::create_dir(&state).map_err(Error::io(state.display()))?;
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        let ws = WorkspaceNameBuf::from(name);
        let mut tx = repo.start_transaction();
        block_on(tx.repo_mut().edit(ws.clone(), &commit)).ctx("opening the change for editing")?;
        let repo = self.commit(tx, &format!("open working copy {name}"), provenance)?;
        let wc = LoomWorkingCopyFactory
            .init_working_copy(
                repo.store().clone(),
                path.to_path_buf(),
                state,
                repo.op_id().clone(),
                ws,
                &self.settings,
            )
            .ctx("creating the working copy")?;
        let mut locked = block_on(wc.start_mutation()).ctx("locking the working copy")?;
        block_on(locked.check_out(&commit)).ctx("writing the working copy's files")?;
        block_on(locked.finish(repo.op_id().clone())).ctx("saving the working copy state")?;
        self.info(&commit)
    }

    fn load_wc(&self, name: &str, path: &Path) -> Result<Box<dyn jj_lib::working_copy::WorkingCopy>> {
        LoomWorkingCopyFactory
            .load_working_copy(
                self.loader.store().clone(),
                path.to_path_buf(),
                self.wc_state_path(name),
                &self.settings,
            )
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
            let builder = block_on(t.repo_mut().rewrite_commit(&current)).set_tree(new_tree).detach();
            target = block_on(write_unique(t.repo_mut(), builder)).ctx("writing the snapshot")?;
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

    /// The hidden commit holding the files of nested repositories in a working copy, if any were found.
    pub fn nested_backup(&self, name: &str) -> Result<Option<String>> {
        let repo = self.head()?;
        let ref_name = GitRefNameBuf::from(format!("refs/loom/nested/{name}"));
        Ok(repo.view().get_git_ref(&ref_name).as_normal().map(to_hex))
    }

    // ---- changes ----

    /// Sets the description (message) of the working copy's change.
    pub fn describe(&self, name: &str, message: &str, provenance: &Provenance) -> Result<ChangeInfo> {
        let repo = self.head()?;
        let commit = self.resolve(&repo, &Rev::WorkingCopy(name))?;
        let mut tx = repo.start_transaction();
        let builder = block_on(tx.repo_mut().rewrite_commit(&commit)).set_description(message).detach();
        let new = block_on(write_unique(tx.repo_mut(), builder)).ctx("describing the change")?;
        self.commit(tx, &format!("describe change {}", commit.change_id().reverse_hex()), provenance)?;
        self.info(&new)
    }

    /// Starts a new, empty change on top of the working copy's change; the working copy edits it from now on.
    pub fn new_change(&self, name: &str, provenance: &Provenance) -> Result<ChangeInfo> {
        let repo = self.head()?;
        let commit = self.resolve(&repo, &Rev::WorkingCopy(name))?;
        let mut tx = repo.start_transaction();
        let new = block_on(tx.repo_mut().check_out(WorkspaceNameBuf::from(name), &commit)).ctx("starting a change")?;
        self.commit(tx, "new change", provenance)?;
        self.info(&new)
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
        let repo = self.head()?;
        let source = self.resolve(&repo, source)?;
        let dest = self.resolve(&repo, dest)?;
        let mut tx = repo.start_transaction();
        // jj's `move_commits` writes each rebased commit itself, and refuses one whose id already exists, which is
        // what moving a stack back onto a parent it had within the same second produces. The same walk is done here
        // so every rewritten commit goes through `write_unique`.
        let new_parents = std::collections::HashMap::from([(source.id().clone(), vec![dest.id().clone()])]);
        let mut rebased: Vec<CommitId> = vec![];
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
                write_unique(rewriter.repo_mut(), builder).await?;
                rebased.push(old.id().clone());
                Ok(())
            },
        ))
        .ctx("rebasing")?;
        let repo = self.commit(
            tx,
            &format!("rebase change {} onto {}", source.change_id().reverse_hex(), to_hex(dest.id())),
            provenance,
        )?;
        let mut out = vec![];
        for old in &rebased {
            let old_commit = repo.store().get_commit(old).ctx("reading a rebased commit")?;
            let now = self.resolve(&repo, &Rev::Change(&old_commit.change_id().reverse_hex()))?;
            out.push(self.info(&now)?);
        }
        out.sort_by(|a, b| a.change_id.cmp(&b.change_id));
        Ok(out)
    }

    /// Resolves a conflicted path of a change by taking one side (0 = the first added side, as listed by the engine).
    pub fn resolve_take(&self, rev: &Rev<'_>, path: &str, side: usize, provenance: &Provenance) -> Result<ChangeInfo> {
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
        let repo = self.head()?;
        self.info(&self.resolve(&repo, &Rev::Change(&new.change_id().reverse_hex()))?)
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
        if let Some(native) = self.native() {
            stats.native_objects = Some(native.object_count().ctx("counting objects")? as u64);
        }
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
