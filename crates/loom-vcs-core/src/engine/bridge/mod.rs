//! Moving commits in and out of a store: from and to git repositories, and between stores as bundles.

mod remote;

pub use self::remote::{ALWAYS_PROTECTED, FetchReport, PushReport};

use std::path::Path;

use futures::StreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::revset::RevsetExpression;

use super::model::{ChangeInfo, Provenance, Repo, Rev, StoreImpl, block_on};
use super::store::{GitObjectSource, ImportRef, Store as _};
use crate::error::{EngineContext as _, Error, Result};
use crate::git_cmd;

/// Opens a git repository for reading objects only: no hooks, no config-driven programs.
pub(crate) fn open_git_readonly(path: &Path) -> Result<gix::Repository> {
    let opts = gix::open::Options::isolated().strict_config(false);
    gix::open_opts(path, opts).ctx("opening a git repository")
}

impl Repo {
    /// Imports the commit `git_ref` names in the git repository at `git_path` (and all its ancestors), and points the
    /// local bookmark `bookmark` at it. The source repository is only read.
    pub fn import_git_ref(
        &self,
        git_path: &Path,
        git_ref: &str,
        bookmark: &str,
        provenance: &Provenance,
    ) -> Result<ChangeInfo> {
        let _context = self.enter(provenance);
        let import = ImportRef { source_ref: git_ref.to_string(), store_ref: format!("refs/loom/import/{bookmark}") };
        let report = self
            .store_impl()
            .as_store()
            .import_git(&GitObjectSource::Repository(git_path.to_path_buf()), std::slice::from_ref(&import))?;
        let (_, commit_id) = report.refs.into_iter().next().ok_or_else(|| Error::NotFound(git_ref.to_string()))?;
        let repo = self.head()?;
        let commit = repo.store().get_commit(&commit_id).ctx("reading the imported commit")?;
        let mut tx = repo.start_transaction();
        block_on(tx.repo_mut().add_head(&commit)).ctx("adding the imported commit")?;
        tx.repo_mut().set_local_bookmark_target(RefName::new(bookmark), RefTarget::normal(commit_id));
        self.commit(tx, &format!("import {git_ref} from git"), provenance)?;
        self.info(&commit)
    }

    /// Writes a revision (and its ancestors) as git objects into the store's git repository; returns the git commit
    /// id. With the git backend the commit already is a git commit. Conflicted commits are refused.
    pub fn export_git(&self, rev: &Rev<'_>) -> Result<String> {
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        if let Some(conflicted) = self.conflicted_in_history(&repo, &commit)? {
            return Err(Error::Refused(format!(
                "commit {conflicted} is conflicted and would reach git with this export; resolve it first"
            )));
        }
        Ok(self.store_impl().as_store().export_git(commit.id())?.0)
    }

    /// The first conflicted commit that sending `commit` to git would carry along: the commit itself, or an ancestor
    /// git does not have yet (not reachable from an imported or remote-tracking ref). A clean commit on a conflicted
    /// parent would otherwise hand the engine's conflict encoding to plain git through that parent.
    pub(in crate::engine) fn conflicted_in_history(
        &self,
        repo: &ReadonlyRepo,
        commit: &Commit,
    ) -> Result<Option<String>> {
        if commit.has_conflict() {
            return Ok(Some(commit.id().hex()));
        }
        let known: Vec<CommitId> = match self.store_impl() {
            StoreImpl::Git(store) => {
                let out = git_cmd::run(
                    store.git_dir(),
                    ["for-each-ref", "--format=%(objectname)", "refs/loom/import/", "refs/remotes/"],
                )?;
                let mut known = vec![];
                for id in String::from_utf8_lossy(&out.stdout).lines().filter_map(CommitId::try_from_hex) {
                    // A ref whose operation never got published names a commit the engine has not indexed.
                    if block_on(repo.index().has_id(&id)).ctx("looking up a commit")? {
                        known.push(id);
                    }
                }
                known
            }
        };
        let new = RevsetExpression::commits(vec![commit.id().clone()])
            .ancestors()
            .minus(&RevsetExpression::commits(known).ancestors())
            .evaluate(repo)
            .ctx("finding the commits git does not have")?;
        let mut ids = new.stream();
        while let Some(id) = block_on(ids.next()) {
            let id = id.ctx("walking the commits git does not have")?;
            if &id == repo.store().root_commit_id() {
                continue;
            }
            if repo.store().get_commit(&id).ctx("reading a commit")?.has_conflict() {
                return Ok(Some(id.hex()));
            }
        }
        Ok(None)
    }

    /// Writes a bundle of `rev` and its ancestors that are not ancestors of `have`, to send to another store.
    pub fn bundle_export(&self, rev: &Rev<'_>, have: &[Rev<'_>], out: &Path) -> Result<()> {
        let repo = self.head()?;
        let tip = self.resolve(&repo, rev)?;
        let have: Vec<CommitId> =
            have.iter().map(|r| self.resolve(&repo, r).map(|c| c.id().clone())).collect::<Result<_>>()?;
        match self.store_impl() {
            StoreImpl::Git(store) => {
                let git_dir = store.git_dir();
                let tip_ref = format!("refs/loom/bundle/{}", tip.id().hex());
                git_cmd::run(git_dir, ["update-ref", tip_ref.as_str(), &tip.id().hex()])?;
                let mut args: Vec<String> = vec!["bundle".into(), "create".into(), "--quiet".into()];
                args.push(out.display().to_string());
                args.push(tip_ref.clone());
                args.extend(have.iter().map(|h| format!("^{}", h.hex())));
                git_cmd::run(git_dir, &args).map(|_| ())
            }
        }
    }

    /// Imports a bundle from another store. Every commit in it becomes visible; a change edited on both sides shows
    /// as one change with two commits (divergent), never as an overwrite.
    pub fn bundle_import(&self, bundle_path: &Path, provenance: &Provenance) -> Result<Vec<ChangeInfo>> {
        let _context = self.enter(provenance);
        let ids: Vec<CommitId> = match self.store_impl() {
            StoreImpl::Git(store) => {
                let git_dir = store.git_dir();
                let before = store.packs_before();
                // Kept as a pack, never unpacked into loose objects, so the pack and its index are all there is to
                // flush with the operation that makes these commits visible.
                git_cmd::run(
                    git_dir,
                    ["-c", "fetch.unpackLimit=1", "-c", "transfer.unpackLimit=1", "fetch", "--quiet", "--no-tags"]
                        .iter()
                        .map(std::ffi::OsStr::new)
                        .chain([
                            bundle_path.as_os_str(),
                            std::ffi::OsStr::new("+refs/loom/bundle/*:refs/loom/bundle-in/*"),
                        ]),
                )?;
                store.wrote_packs(&before);
                let out = git_cmd::run(git_dir, ["bundle", "list-heads", &bundle_path.display().to_string()])?;
                let heads: Vec<(CommitId, String)> = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter_map(|l| l.split_once(' '))
                    .filter_map(|(id, name)| Some((CommitId::try_from_hex(id)?, name.to_string())))
                    .collect();
                for (_, name) in &heads {
                    if let Some(hex) = name.strip_prefix("refs/loom/bundle/") {
                        store.wrote_ref(&format!("refs/loom/bundle-in/{hex}"));
                    }
                }
                // The same check as any other import: a tip whose trees the engine cannot read never reaches it.
                for (id, _) in &heads {
                    let hex = id.hex();
                    if let Some(problem) = crate::engine::store_git::import_check::check_new_trees(git_dir, &hex)? {
                        let refused = format!("refs/loom/refused/bundle/{hex}");
                        git_cmd::run(git_dir, ["update-ref", refused.as_str(), hex.as_str()])?;
                        store.wrote_ref(&refused);
                        store.flush_pending()?;
                        let staged = format!("refs/loom/bundle-in/{hex}");
                        git_cmd::run(git_dir, ["update-ref", "-d", staged.as_str(), hex.as_str()])?;
                        return Err(Error::Refused(format!(
                            "the bundle's commit {hex} cannot be imported: {problem}. Its objects are kept in the store \
                             under {refused}"
                        )));
                    }
                }
                let ids: Vec<CommitId> = heads.into_iter().map(|(id, _)| id).collect();
                store.git_backend().import_head_commits(ids.iter()).ctx("recording the bundle's commits")?;
                ids
            }
        };
        let repo = self.head()?;
        let mut tx = repo.start_transaction();
        let mut commits = vec![];
        for id in &ids {
            commits.push(repo.store().get_commit(id).ctx("reading a bundled commit")?);
        }
        block_on(tx.repo_mut().add_heads(&commits)).ctx("adding the bundle's commits")?;
        self.commit(tx, "import bundle", provenance)?;
        commits.iter().map(|c| self.info(c)).collect()
    }
}
