//! Fetch from and push to git remotes, on the bridge only, with the hardened invocation.
//!
//! - Fetch brings every branch of a remote into `refs/remotes/<remote>/*`, with negotiation tips limited to that
//!   remote's own refs. Each new tip's trees are checked before the engine sees it; a tip the engine cannot read is
//!   kept under `refs/loom/refused/` and reported. Fetch never deletes a remote-tracking ref.
//! - Push sends one commit to one branch with `--force-with-lease`, whose expected value is the bridge's own
//!   remote-tracking ref, so there is no second source of truth for the lease. A push to a protected branch is refused
//!   before any network call, a push never deletes a remote branch, and when a push replaces a head the old head is
//!   kept under `refs/loom/keep/<branch>/<n>`.

use std::path::{Path, PathBuf as PathBufOwned};

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::GitRefNameBuf;
use jj_lib::repo::Repo as _;

use crate::engine::model::{Provenance, Repo, Rev, StoreImpl, block_on};
use crate::engine::store::Store as _;
use crate::error::{EngineContext as _, Error, Result};
use crate::git_cmd;

/// Branches loom vcs never pushes to, whatever the caller asks.
pub const ALWAYS_PROTECTED: &[&str] = &["main", "master", "trunk", "release", "desktop-app"];

/// What a fetch brought.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchReport {
    /// Remote branches and the commit each now points at, for every branch that moved or appeared.
    pub updated: Vec<(String, String)>,
    /// Remote branches whose new commit the engine cannot read, each with the reason; kept in git form.
    pub refused: Vec<(String, String)>,
}

/// What a push did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushReport {
    pub branch: String,
    pub commit: String,
    /// The remote head the push replaced, if any; kept under `refs/loom/keep/<branch>/<n>`.
    pub replaced: Option<String>,
}

fn valid_branch(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.ends_with('/')
        && !name.ends_with(".lock")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
    if ok { Ok(()) } else { Err(Error::Refused(format!("{name:?} is not a branch name loom vcs pushes"))) }
}

fn git_out(git_dir: &Path, args: &[&str]) -> Result<String> {
    let out = git_cmd::run(git_dir, args)?;
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn ref_value(git_dir: &Path, name: &str) -> Result<Option<String>> {
    let out = git_cmd::command(git_dir)?
        .args(["rev-parse", "--verify", "--quiet", &format!("{name}^{{commit}}")])
        .output()
        .map_err(Error::io("running git"))?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

fn hardened_net(git_dir: &Path, args: &[&str]) -> Result<std::process::Output> {
    let mut all =
        vec!["-c", "protocol.file.allow=always", "-c", "core.fsync=reference,pack", "-c", "core.fsyncMethod=fsync"];
    all.extend_from_slice(args);
    let mut cmd = git_cmd::command(git_dir)?;
    cmd.args(&all);
    cmd.output().map_err(Error::io("running git"))
}

impl Repo {
    fn bridge_dir(&self) -> PathBufOwned {
        match self.store_impl() {
            StoreImpl::Git(store) => store.git_dir().to_path_buf(),
        }
    }

    /// Fetches every branch of `url` into `refs/remotes/<remote>/*`. New tips the engine can read become visible
    /// (each as the git ref of its remote-tracking branch, so the operation log records it); tips it cannot read
    /// are kept under `refs/loom/refused/` and reported. A branch gone from the remote keeps its tracking ref.
    pub fn fetch(&self, remote: &str, url: &str, provenance: &Provenance) -> Result<FetchReport> {
        let _context = self.enter(provenance);
        valid_branch(remote)?;
        let StoreImpl::Git(store) = self.store_impl();
        let git_dir = self.bridge_dir();
        let incoming = format!("refs/loom/incoming/remotes/{remote}");
        let out = hardened_net(
            &git_dir,
            &[
                "fetch",
                "--no-tags",
                "--quiet",
                &format!("--negotiation-tip=refs/remotes/{remote}/*"),
                url,
                &format!("+refs/heads/*:{incoming}/*"),
            ],
        )?;
        if !out.status.success() {
            return Err(Error::Engine {
                context: format!("fetching {remote}"),
                message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        let listed =
            git_out(&git_dir, &["for-each-ref", "--format=%(objectname) %(refname)", &format!("{incoming}/")])?;
        let mut report = FetchReport::default();
        let mut imported: Vec<(String, CommitId)> = vec![];
        for line in listed.lines() {
            let Some((id, name)) = line.split_once(' ') else { continue };
            let branch = name.trim_start_matches(&format!("{incoming}/")).to_string();
            let tracking = format!("refs/remotes/{remote}/{branch}");
            if ref_value(&git_dir, &tracking)?.as_deref() != Some(id) {
                let exclude = format!("{incoming}/*");
                match crate::engine::store_git::import_check::check_new_trees(&git_dir, id, &exclude)? {
                    Some(problem) => {
                        let refused = format!("refs/loom/refused/remotes/{remote}/{branch}");
                        git_cmd::run(&git_dir, ["update-ref", refused.as_str(), id])?;
                        report.refused.push((branch.clone(), format!("commit {id}: {problem}; kept under {refused}")));
                    }
                    None => {
                        git_cmd::run(&git_dir, ["update-ref", tracking.as_str(), id])?;
                        report.updated.push((branch.clone(), id.to_string()));
                        let commit = CommitId::try_from_hex(id).ok_or_else(|| Error::NotFound(id.to_string()))?;
                        imported.push((tracking, commit));
                    }
                }
            }
            git_cmd::run(&git_dir, ["update-ref", "-d", name, id])?;
        }
        if imported.is_empty() {
            return Ok(report);
        }
        store.git_backend().import_head_commits(imported.iter().map(|(_, id)| id)).ctx("recording fetched commits")?;
        let repo = self.head()?;
        let mut tx = repo.start_transaction();
        for (tracking, id) in &imported {
            let commit = repo.store().get_commit(id).ctx("reading a fetched commit")?;
            block_on(tx.repo_mut().add_head(&commit)).ctx("adding a fetched commit")?;
            tx.repo_mut().set_git_ref_target(&GitRefNameBuf::from(tracking.as_str()), RefTarget::normal(id.clone()));
        }
        self.commit(tx, &format!("fetch {remote}"), provenance)?;
        Ok(report)
    }

    /// Pushes a revision's commit to `branch` on `url`, leased against the bridge's own tracking ref
    /// `refs/remotes/<remote>/<branch>` (no tracking ref: the branch must not exist on the remote). Refused before any
    /// network call for a protected branch (`ALWAYS_PROTECTED` plus `protected`), a conflicted change or the root
    /// commit. A replaced remote head is kept under `refs/loom/keep/<branch>/<n>`.
    pub fn push(
        &self,
        remote: &str,
        url: &str,
        branch: &str,
        rev: &Rev<'_>,
        protected: &[&str],
        provenance: &Provenance,
    ) -> Result<PushReport> {
        let _context = self.enter(provenance);
        valid_branch(remote)?;
        valid_branch(branch)?;
        if ALWAYS_PROTECTED.contains(&branch) || protected.contains(&branch) {
            return Err(Error::Refused(format!("{branch} is protected: loom vcs never pushes to it")));
        }
        let repo = self.head()?;
        let commit = self.resolve(&repo, rev)?;
        if commit.id() == repo.store().root_commit_id() {
            return Err(Error::Refused("the root commit cannot be pushed".into()));
        }
        if commit.has_conflict() {
            return Err(Error::Refused(format!("{branch}: a conflicted change cannot be pushed; resolve it first")));
        }
        let id = commit.id().hex();
        let git_dir = self.bridge_dir();
        let tracking = format!("refs/remotes/{remote}/{branch}");
        let expected = ref_value(&git_dir, &tracking)?;
        if expected.as_deref() == Some(id.as_str()) {
            return Ok(PushReport { branch: branch.to_string(), commit: id, replaced: None });
        }
        let lease = format!("--force-with-lease=refs/heads/{branch}:{}", expected.as_deref().unwrap_or(""));
        let refspec = format!("{id}:refs/heads/{branch}");
        let out = hardened_net(&git_dir, &["push", "--quiet", "--no-verify", &lease, url, &refspec])?;
        if !out.status.success() {
            let message = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if message.contains("stale info") || message.contains("rejected") {
                return Err(Error::Refused(format!(
                    "{branch} moved on {remote} since the last fetch; nothing was pushed. Fetch, then decide: {message}"
                )));
            }
            return Err(Error::Engine { context: format!("pushing {branch} to {remote}"), message });
        }
        let replaced = expected.filter(|old| *old != id);
        if let Some(old) = &replaced {
            let prefix = format!("refs/loom/keep/{branch}/");
            let n = git_out(&git_dir, &["for-each-ref", "--format=%(refname)", &prefix])?.lines().count() + 1;
            git_cmd::run(&git_dir, ["update-ref", &format!("{prefix}{n}"), old.as_str()])?;
        }
        git_cmd::run(&git_dir, ["update-ref", tracking.as_str(), id.as_str()])?;
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_git_ref_target(&GitRefNameBuf::from(tracking.as_str()), RefTarget::normal(commit.id().clone()));
        self.commit(tx, &format!("push {branch} to {remote}"), provenance)?;
        Ok(PushReport { branch: branch.to_string(), commit: id, replaced })
    }
}
