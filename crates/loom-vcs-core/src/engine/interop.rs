//! Moving commits in and out of a store: from and to git repositories, and between stores as bundles.

use std::path::Path;

use jj_lib::backend::CommitId;
use jj_lib::git_backend::GitBackend;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::RefName;
use jj_lib::repo::Repo as _;

use super::native::{bridge::Bridge, bundle};
use super::{BackendKind, ChangeInfo, Provenance, Rev, Store, block_on};
use crate::error::{EngineContext as _, Error, Result};
use crate::git_cmd;

/// Opens a git repository for reading objects only: no hooks, no config-driven programs.
fn open_git_readonly(path: &Path) -> Result<gix::Repository> {
    let opts = gix::open::Options::isolated().strict_config(false);
    gix::open_opts(path, opts).ctx("opening a git repository")
}

impl Store {
    /// Imports the commit `git_ref` names in the git repository at `git_path` (and all its ancestors), and points the
    /// local bookmark `bookmark` at it. The source repository is only read.
    pub fn import_git_ref(
        &self,
        git_path: &Path,
        git_ref: &str,
        bookmark: &str,
        provenance: &Provenance,
    ) -> Result<ChangeInfo> {
        let source = open_git_readonly(git_path)?;
        let tip = source
            .find_reference(git_ref)
            .ctx("finding the git ref")?
            .peel_to_commit()
            .ctx("peeling the git ref to a commit")?
            .id;
        let commit_id = match self.kind {
            BackendKind::Native => {
                let native = self.native().expect("native store");
                native.batch(|| Bridge::new(native, &source).import_commit(tip)).ctx("importing from git")?
            }
            BackendKind::Git => {
                // The git backend reads commits from the store's own repository, so the objects are copied there.
                let fetch_ref = format!("+{tip}:refs/loom/import/{bookmark}");
                git_cmd::run(
                    &self.git_dir(),
                    ["-c", "protocol.file.allow=always", "fetch", "--no-tags", "--quiet"]
                        .iter()
                        .map(std::ffi::OsStr::new)
                        .chain([git_path.as_os_str(), std::ffi::OsStr::new(&fetch_ref)]),
                )?;
                let id = CommitId::from_bytes(tip.as_bytes());
                let backend = self.loader.store().backend_impl::<GitBackend>().expect("git store");
                backend.import_head_commits([&id]).ctx("recording the imported commits")?;
                id
            }
        };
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
        if commit.has_conflict() {
            return Err(Error::Refused("a conflicted change cannot be exported to git; resolve it first".into()));
        }
        match self.kind {
            BackendKind::Git => Ok(commit.id().hex()),
            BackendKind::Native => self.export_native_to(commit.id(), &self.git_dir()),
        }
    }

    /// Exports into any git repository (used to prove that export does not depend on the target).
    pub fn export_git_to(&self, rev: &Rev<'_>, git_dir: &Path) -> Result<String> {
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        match self.kind {
            BackendKind::Git => Err(Error::Refused("the git backend's commits already are git commits".into())),
            BackendKind::Native => self.export_native_to(commit.id(), git_dir),
        }
    }

    fn export_native_to(&self, id: &CommitId, git_dir: &Path) -> Result<String> {
        let native = self.native().expect("native store");
        let target = open_git_readonly(git_dir)?;
        if git_dir != self.git_dir() {
            let git = Bridge::fresh(native, &target).export_commit(id).ctx("exporting to git")?;
            return Ok(git.to_string());
        }
        let git = native.batch(|| Bridge::new(native, &target).export_commit(id)).ctx("exporting to git")?;
        Ok(git.to_string())
    }

    /// Writes a bundle of `rev` and its ancestors that are not ancestors of `have`, to send to another store.
    pub fn bundle_export(&self, rev: &Rev<'_>, have: &[Rev<'_>], out: &Path) -> Result<()> {
        let repo = self.head()?;
        let tip = self.resolve(&repo, rev)?;
        let have: Vec<CommitId> =
            have.iter().map(|r| self.resolve(&repo, r).map(|c| c.id().clone())).collect::<Result<_>>()?;
        match self.kind {
            BackendKind::Native => {
                let bytes = bundle::export(self.native().expect("native store"), &[tip.id().clone()], &have)
                    .ctx("writing a bundle")?;
                std::fs::write(out, bytes).map_err(Error::io(out.display()))
            }
            BackendKind::Git => {
                let tip_ref = format!("refs/loom/bundle/{}", tip.id().hex());
                git_cmd::run(&self.git_dir(), ["update-ref", tip_ref.as_str(), &tip.id().hex()])?;
                let mut args: Vec<String> = vec!["bundle".into(), "create".into(), "--quiet".into()];
                args.push(out.display().to_string());
                args.push(tip_ref.clone());
                args.extend(have.iter().map(|h| format!("^{}", h.hex())));
                git_cmd::run(&self.git_dir(), &args).map(|_| ())
            }
        }
    }

    /// Imports a bundle from another store. Every commit in it becomes visible; a change edited on both sides shows
    /// as one change with two commits (divergent), never as an overwrite.
    pub fn bundle_import(&self, bundle_path: &Path, provenance: &Provenance) -> Result<Vec<ChangeInfo>> {
        let ids: Vec<CommitId> = match self.kind {
            BackendKind::Native => {
                let bytes = std::fs::read(bundle_path).map_err(Error::io(bundle_path.display()))?;
                bundle::import(self.native().expect("native store"), &bytes).ctx("reading a bundle")?
            }
            BackendKind::Git => {
                git_cmd::run(
                    &self.git_dir(),
                    ["fetch", "--quiet", "--no-tags"].iter().map(std::ffi::OsStr::new).chain([
                        bundle_path.as_os_str(),
                        std::ffi::OsStr::new("+refs/loom/bundle/*:refs/loom/bundle-in/*"),
                    ]),
                )?;
                let out = git_cmd::run(&self.git_dir(), ["bundle", "list-heads", &bundle_path.display().to_string()])?;
                let ids: Vec<CommitId> = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .filter_map(|l| l.split_whitespace().next())
                    .filter_map(CommitId::try_from_hex)
                    .collect();
                let backend = self.loader.store().backend_impl::<GitBackend>().expect("git store");
                backend.import_head_commits(ids.iter()).ctx("recording the bundle's commits")?;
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
