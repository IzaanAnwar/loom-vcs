//! The model over any store: changes, working copies, snapshots, rebase, conflicts as data and the operation log.
//! Everything outside the engine sees only the types declared here.

mod nested;
mod place;
pub(crate) mod settings;
mod working_copy;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt as _;
use jj_lib::backend::{ChangeId, CommitId, MillisSinceEpoch, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::commit_builder::DetachedCommitBuilder;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::lock::FileLock;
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
use jj_lib::transaction::{Transaction, UnpublishedOperation};
use jj_lib::working_copy::{LockedWorkingCopy, SnapshotOptions, WorkingCopyFactory as _};

pub use self::settings::{Identity, StoreOptions};
use self::working_copy::LoomWorkingCopyFactory;
use super::store::{BackendKind, Store};
use super::store_git::{self, GitStore, durable};
#[cfg(feature = "native-store")]
use super::store_native::{NativeBackend, NativeStore};
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;

/// In a working copy's state directory: the canonical path of the directory the state belongs to.
const WC_PATH_FILE: &str = "loom-wc-path";
/// How often an update of a working copy's files starts over because one of them changed meanwhile.
const UPDATE_TRIES: usize = 3;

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

/// The commit store under a repository, by kind, for the few operations that differ between stores.
#[derive(Clone, Debug)]
pub(crate) enum StoreImpl {
    Git(Arc<GitStore>),
    #[cfg(feature = "native-store")]
    Native(Arc<NativeStore>),
}

impl StoreImpl {
    pub(crate) fn as_store(&self) -> &dyn Store {
        match self {
            StoreImpl::Git(s) => s.as_ref(),
            #[cfg(feature = "native-store")]
            StoreImpl::Native(s) => s.as_ref(),
        }
    }
}

/// One repository's history on this device: a store plus the model operations on it.
pub struct Repo {
    root: PathBuf,
    settings: UserSettings,
    store: StoreImpl,
    loader: RepoLoader,
}

pub(crate) fn block_on<F: std::future::Future>(f: F) -> F::Output {
    pollster::block_on(f)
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

/// Checks `commit` out, or fails: jj skips a file it cannot write and reports success.
fn check_out_whole(locked: &mut dyn LockedWorkingCopy, commit: &Commit) -> Result<()> {
    let stats = block_on(locked.check_out(commit)).ctx("writing the working copy's files")?;
    if stats.skipped_files > 0 {
        return Err(Error::Refused(format!(
            "{} of the change's files cannot be written: this file system does not tell their names from others in it",
            stats.skipped_files
        )));
    }
    Ok(())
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
            #[cfg(feature = "native-store")]
            BackendKind::Native => NativeStore::init(root, &settings)?,
        }
        Self::open(root, opts)
    }

    /// Opens an existing store.
    pub fn open(root: &Path, opts: &StoreOptions) -> Result<Self> {
        let settings = settings::user_settings(opts)?;
        let store = match store_git::recorded_backend(root)?.as_str() {
            "git" => StoreImpl::Git(Arc::new(GitStore::open(root, &settings)?)),
            #[cfg(feature = "native-store")]
            NativeBackend::NAME => StoreImpl::Native(Arc::new(NativeStore::open(root)?)),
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
            Signer::new(None, vec![]),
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
        Ok(Self { root: root.to_path_buf(), settings, store, loader })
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
        block_on(self.loader.load_at_head(None)).ctx("loading the store")
    }

    #[cfg(feature = "native-store")]
    pub(crate) fn native(&self) -> Option<&NativeBackend> {
        match &self.store {
            StoreImpl::Native(s) => Some(s.native()),
            StoreImpl::Git(_) => None,
        }
    }

    /// Writes and publishes a transaction with its provenance.
    pub(in crate::engine) fn commit(
        &self,
        tx: Transaction,
        description: &str,
        provenance: &Provenance,
    ) -> Result<Arc<ReadonlyRepo>> {
        self.publish(self.write_operation(tx, description, provenance)?)
    }

    /// Writes a transaction's operation without publishing it: nothing sees it until `publish`.
    fn write_operation(
        &self,
        mut tx: Transaction,
        description: &str,
        provenance: &Provenance,
    ) -> Result<UnpublishedOperation> {
        for (k, v) in provenance {
            tx.set_attribute(k.clone(), v.clone());
        }
        block_on(tx.repo_mut().rebase_descendants()).ctx("rebasing descendants")?;
        kill_point("tx.write.before");
        block_on(tx.write(description)).ctx("writing the operation")
    }

    fn publish(&self, unpublished: UnpublishedOperation) -> Result<Arc<ReadonlyRepo>> {
        #[cfg(feature = "native-store")]
        if let Some(native) = self.native() {
            native.sync().ctx("syncing objects to disk")?;
        }
        kill_point("tx.publish.before");
        let repo = block_on(unpublished.publish()).ctx("publishing the operation")?;
        kill_point("tx.publish.after");
        Ok(repo)
    }

    pub(in crate::engine) fn resolve(&self, repo: &ReadonlyRepo, rev: &Rev<'_>) -> Result<Commit> {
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

    /// For the native store: whether a commit, and how many trees under it, are kept as their original git bytes
    /// because re-encoding them from the engine's fields would not give the same git id. `None` for the git backend,
    /// whose objects always are the original git objects.
    pub fn verbatim_git_objects(&self, rev: &Rev<'_>) -> Result<Option<VerbatimObjects>> {
        #[cfg(feature = "native-store")]
        if let Some(native) = self.native() {
            return self.native_verbatim(native, rev).map(Some);
        }
        let _ = rev;
        Ok(None)
    }

    #[cfg(feature = "native-store")]
    fn native_verbatim(&self, native: &NativeBackend, rev: &Rev<'_>) -> Result<VerbatimObjects> {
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
        Ok(VerbatimObjects { commit: stored.git_raw.is_some(), trees })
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
    fn check_wc_path(state: &Path, path: &Path) -> Result<PathBuf> {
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
        Ok(canonical)
    }

    /// Takes the lock on `what`, which no other process holds at the same time.
    fn lock(&self, what: &str) -> Result<FileLock> {
        let dir = self.root.join("locks");
        std::fs::create_dir_all(&dir).map_err(Error::io(dir.display()))?;
        FileLock::lock(dir.join(format!("{what}.lock"))).ctx("locking the store's working copies")
    }

    /// Takes the lock on one working copy: whoever holds it is the only one to save it or to move it to another
    /// change. Taken before the current operation is read, or that operation may be older than the last holder's.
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
        self.create_working_copy(name, path, &format!("add working copy {name}"), provenance, |repo, tx| {
            let parent = match parent {
                Some(rev) => self.resolve(repo, rev)?,
                None => block_on(repo.store().root_commit()),
            };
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
        self.create_working_copy(name, path, &format!("open working copy {name}"), provenance, |repo, tx| {
            let commit = self.resolve(repo, rev)?;
            block_on(tx.repo_mut().edit(name.into(), &commit)).ctx("opening the change for editing")?;
            Ok(commit)
        })
    }

    /// Makes a working copy out of sight and publishes it whole. The one step that makes it exist is publishing the
    /// operation that registers it, which comes last: until then no lookup finds the name, and what a killed attempt
    /// leaves (a hidden directory beside `path`, the state, files already moved to `path`) is nobody's. The next
    /// request for the name or the directory sets that aside and starts over.
    fn create_working_copy(
        &self,
        name: &str,
        path: &Path,
        description: &str,
        provenance: &Provenance,
        start: impl FnOnce(&ReadonlyRepo, &mut Transaction) -> Result<Commit>,
    ) -> Result<ChangeInfo> {
        let state = self.wc_state_path(name)?;
        std::fs::create_dir_all(path).map_err(Error::io(path.display()))?;
        let target = path.canonicalize().map_err(Error::io(path.display()))?;
        let _table = self.lock("working-copies")?;
        let repo = self.head()?;
        self.claim(&repo, name, &state, &target)?;
        // Made before the state: state without it means its files were moved to `target`.
        let stage = place::stage(&target, "new")?;
        std::fs::create_dir(&state).map_err(Error::io(state.display()))?;
        durable::write_atomic(&state.join(WC_PATH_FILE), target.as_os_str().as_encoded_bytes())?;
        let mut tx = repo.start_transaction();
        let commit = start(&repo, &mut tx)?;
        let operation = self.write_operation(tx, description, provenance)?;
        let op_id = operation.operation().id().clone();
        let wc = LoomWorkingCopyFactory
            .init_working_copy(
                repo.store().clone(),
                stage.clone(),
                state.clone(),
                op_id.clone(),
                name.into(),
                &self.settings,
            )
            .ctx("creating the working copy")?;
        let mut locked = block_on(wc.start_mutation()).ctx("locking the working copy")?;
        check_out_whole(locked.as_mut(), &commit)?;
        block_on(locked.finish(op_id)).ctx("saving the working copy state")?;
        durable::sync_tree(&stage)?;
        durable::sync_tree(&state)?;
        durable::sync_dir(&self.root.join("wc"))?;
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
        self.publish(operation)?;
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
            let moved_in = !place::beside(&bound, "new").exists();
            if moved_in && bound.is_dir() && !place::is_empty_dir(&bound)? {
                place::set_aside(&bound, &bound)?;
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

    /// Whether the operation a working copy's state was saved at is in the operation log, which is what tells a
    /// working copy that was undone from one that never existed.
    fn was_published(&self, repo: &ReadonlyRepo, state: &Path) -> Result<bool> {
        // Only the state is read; where its files are does not matter.
        let Ok(wc) = self.load_wc(state, &state.join("files")) else { return Ok(false) };
        let mut log = Box::pin(jj_lib::op_walk::walk_ancestors(std::slice::from_ref(repo.operation())));
        while let Some(op) = block_on(log.next()) {
            if op.ctx("walking the operation log")?.id() == wc.operation_id() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Loads the working copy's state for files at `at`.
    fn load_wc(&self, state: &Path, at: &Path) -> Result<Box<dyn jj_lib::working_copy::WorkingCopy>> {
        LoomWorkingCopyFactory
            .load_working_copy(self.loader.store().clone(), at.to_path_buf(), state.to_path_buf(), &self.settings)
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
    /// from its files. A file that changes while the files are updated is saved first, by starting over.
    pub fn snapshot(&self, name: &str, path: &Path, provenance: &Provenance) -> Result<SnapshotOutcome> {
        let _lock = self.lock_wc(name)?;
        let mut saved = None;
        let mut changed = String::new();
        for _ in 0..UPDATE_TRIES {
            let (outcome, changed_now) = self.snapshot_locked(name, path, provenance)?;
            saved = outcome.op_id.clone().or(saved);
            match changed_now {
                None => return Ok(SnapshotOutcome { op_id: saved, ..outcome }),
                Some(path) => changed = path,
            }
        }
        Err(Error::Refused(format!(
            "{changed} keeps changing while the working copy is brought up to date with its change. Everything written \
             so far is saved; snapshot again when it is quiet"
        )))
    }

    /// One try at `snapshot`. Also returns the file that changed while the files were being updated, if one did: the
    /// snapshot is then saved and the files are still to be updated.
    fn snapshot_locked(
        &self,
        name: &str,
        path: &Path,
        provenance: &Provenance,
    ) -> Result<(SnapshotOutcome, Option<String>)> {
        let ws = WorkspaceNameBuf::from(name);
        let repo = self.head()?;
        let current = self.resolve(&repo, &Rev::WorkingCopy(name))?;
        let state = self.wc_state_path(name)?;
        let path = &Self::check_wc_path(&state, path)?;
        let wc = self.load_wc(&state, path)?;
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
        let moved_from = base.filter(|base| base.id() != current.id()).map(|base| base.tree());
        let update = match &moved_from {
            Some(base) => Some(place::Update::prepare(path, base, &current.tree())?),
            None => None,
        };
        let (disk_tree, _stats) = block_on(locked.snapshot(&opts)).ctx("snapshotting the working copy")?;
        kill_point("wc.snapshot.after");
        let new_tree = match (&moved_from, &update) {
            (Some(base), Some(update)) => {
                let edited = update.edits_only(&disk_tree, &current.tree())?;
                if edited.tree_ids() == base.tree_ids() {
                    current.tree()
                } else {
                    let merge = Merge::from_vec(vec![
                        (current.tree(), "current".to_string()),
                        (base.clone(), "last snapshot".to_string()),
                        (edited, "unsaved edits".to_string()),
                    ]);
                    block_on(MergedTree::merge(merge)).ctx("carrying unsaved edits onto the moved change")?
                }
            }
            _ => disk_tree.clone(),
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
        let op = repo.op_id().clone();
        let target_tree = target.tree();
        let update = update.filter(|_| target_tree.tree_ids() != disk_tree.tree_ids());
        let updated_files = update.is_some();
        let changed = match update {
            Some(update) => {
                // Until every file is in place they are the old operation's, so a kill leaves the next snapshot to
                // start over from there.
                block_on(locked.finish(old_op)).ctx("saving the working copy state")?;
                update.check_room(&disk_tree, &target_tree)?;
                let stage = place::stage_update(path)?;
                let placed = self.update_files(&update, &state, &stage, &disk_tree, &target, op);
                std::fs::remove_dir_all(&stage).map_err(Error::io(stage.display()))?;
                placed?
            }
            None => {
                if locked.old_tree().tree_ids() != target_tree.tree_ids() || moved_from.is_some() {
                    block_on(locked.reset(&target)).ctx("recording the working copy state")?;
                }
                block_on(locked.finish(op)).ctx("saving the working copy state")?;
                None
            }
        };
        let change = self.info(&target)?;
        Ok((SnapshotOutcome { op_id, change, updated_files, nested_repos: nested.dirs }, changed))
    }

    /// Writes the files that turn `disk` into `target` in `stage`, then moves them into the working copy. The state
    /// jj keeps of each file (its time, size and conflict markers) holds in either place.
    fn update_files(
        &self,
        update: &place::Update<'_>,
        state: &Path,
        stage: &Path,
        disk: &MergedTree,
        target: &Commit,
        op: OperationId,
    ) -> Result<Option<String>> {
        let staged = self.load_wc(state, stage)?;
        let mut locked = block_on(staged.start_mutation()).ctx("locking the working copy")?;
        check_out_whole(locked.as_mut(), target)?;
        let changed = update.place(stage, disk, &target.tree())?;
        if changed.is_none() {
            block_on(locked.finish(op)).ctx("saving the working copy state")?;
        }
        Ok(changed)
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
        let _lock = self.lock_wc(name)?;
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
        let _lock = self.lock_wc(name)?;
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
        #[cfg(feature = "native-store")]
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
