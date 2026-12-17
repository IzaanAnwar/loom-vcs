//! Fetch from and push to git remotes, on the bridge only, with the hardened invocation.
//!
//! - Fetch brings every branch of a remote into `refs/remotes/<remote>/*`, with negotiation tips limited to that
//!   remote's own refs. Each tip the engine has not recorded yet has its trees checked before the engine sees it; a
//!   tip the engine cannot read is kept under `refs/loom/refused/` (one ref per refused commit) and reported. Fetch
//!   never deletes a remote-tracking ref; one that would block a new branch's name is moved under
//!   `refs/loom/displaced/`.
//! - Push sends one commit to one branch with `--force-with-lease`. It replaces only a branch loom vcs created on that
//!   remote (recorded under `refs/loom/published/<remote>/<branch>`), and only while the remote still has the head
//!   loom vcs last published there: a teammate's branch, or one a teammate moved, is refused whatever a fetch brought
//!   in. A push to a protected branch is refused before any network call, a push never deletes a remote branch, and
//!   when a push replaces a head the old head is kept, durably, under `refs/loom/keep/<branch>/<n>` before the push.
//! - A remote on the local disk must be a bare repository the store was told about (`authorize_local_remote`), so a
//!   push or fetch can never run git inside someone's clone.

use std::path::{Path, PathBuf};

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::GitRefNameBuf;
use jj_lib::repo::Repo as _;

use crate::engine::model::{Provenance, Repo, Rev, StoreImpl, block_on};
use crate::engine::store::Store as _;
use crate::engine::store_git::durable;
use crate::engine::store_git::import_check::check_new_trees;
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;
use crate::git_cmd;

/// Branches loom vcs never pushes to, whatever the caller asks.
pub const ALWAYS_PROTECTED: &[&str] = &["main", "master", "trunk", "release", "desktop-app"];

/// Bare repositories on this disk the store may fetch from and push to, one canonical path per line.
const LOCAL_REMOTES_FILE: &str = "local-remotes";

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

/// The path of a remote on this disk, or `None` for a network URL (`scheme://...` or scp-like `host:path`).
fn local_path(url: &str) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        return Some(PathBuf::from(rest));
    }
    if url.contains("://") {
        return None;
    }
    // A colon before any slash is git's `host:path` form; a single letter before it is a Windows drive.
    if let Some(colon) = url.find(':')
        && colon > 1
        && !url[..colon].contains('/')
    {
        return None;
    }
    Some(PathBuf::from(url))
}

/// The arguments of a fetch of every branch of `url`. `--` keeps a URL that looks like an option a URL.
fn fetch_args(remote: &str, url: &str) -> Vec<String> {
    vec![
        "fetch".into(),
        "--no-tags".into(),
        "--quiet".into(),
        format!("--negotiation-tip=refs/remotes/{remote}/*"),
        "--".into(),
        url.into(),
        format!("+refs/heads/*:refs/loom/incoming/remotes/{remote}/*"),
    ]
}

/// The arguments of a leased push. `--` keeps a URL that looks like an option a URL.
fn push_args(lease: &str, url: &str, refspec: &str) -> Vec<String> {
    vec!["push".into(), "--quiet".into(), "--no-verify".into(), lease.into(), "--".into(), url.into(), refspec.into()]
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

fn hardened_net(git_dir: &Path, args: &[String]) -> Result<std::process::Output> {
    // Transfers are always kept as packs, never unpacked into loose objects: the new packs are all there is to flush.
    let mut cmd = git_cmd::command(git_dir)?;
    cmd.args(["-c", "protocol.file.allow=always", "-c", "fetch.unpackLimit=1", "-c", "transfer.unpackLimit=1"]);
    cmd.args(args);
    cmd.output().map_err(Error::io("running git"))
}

impl Repo {
    fn bridge_dir(&self) -> PathBuf {
        match self.store_impl() {
            StoreImpl::Git(store) => store.git_dir().to_path_buf(),
        }
    }

    fn local_remotes(&self) -> Result<Vec<PathBuf>> {
        let path = self.root().join(LOCAL_REMOTES_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text.lines().filter(|l| !l.is_empty()).map(PathBuf::from).collect()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(Error::io(path.display())(e)),
        }
    }

    /// Lets the store fetch from and push to the bare repository at `path`. A repository with a working tree is
    /// refused: a push would write into its `.git`.
    pub fn authorize_local_remote(&self, path: &Path) -> Result<()> {
        let canonical = path.canonicalize().map_err(Error::io(path.display()))?;
        let repo = gix::open_opts(&canonical, gix::open::Options::isolated())
            .map_err(|e| Error::Refused(format!("{} is not a git repository: {e}", canonical.display())))?;
        if !repo.is_bare() {
            return Err(Error::Refused(format!(
                "{} is not a bare repository; loom vcs pushes only to bare remotes",
                canonical.display()
            )));
        }
        let mut known = self.local_remotes()?;
        if !known.contains(&canonical) {
            known.push(canonical);
            let text: String = known.iter().map(|p| format!("{}\n", p.display())).collect();
            durable::write_atomic(&self.root().join(LOCAL_REMOTES_FILE), text.as_bytes())?;
        }
        Ok(())
    }

    /// Refuses a remote on this disk that was not authorized as a bare repository.
    fn check_remote(&self, url: &str) -> Result<()> {
        let Some(path) = local_path(url) else { return Ok(()) };
        let canonical = path.canonicalize().ok();
        if canonical.is_some_and(|c| self.local_remotes().is_ok_and(|known| known.contains(&c))) {
            return Ok(());
        }
        Err(Error::Refused(format!(
            "{url} is a repository on this disk that was not authorized as a bare remote; nothing was sent"
        )))
    }

    /// Fetches every branch of `url` into `refs/remotes/<remote>/*`. New tips the engine can read become visible
    /// (each as the git ref of its remote-tracking branch, so the operation log records it); tips it cannot read
    /// are kept under `refs/loom/refused/` and reported. A branch gone from the remote keeps its tracking ref.
    pub fn fetch(&self, remote: &str, url: &str, provenance: &Provenance) -> Result<FetchReport> {
        let _context = self.enter(provenance);
        valid_branch(remote)?;
        self.check_remote(url)?;
        let StoreImpl::Git(store) = self.store_impl();
        let git_dir = self.bridge_dir();
        let incoming = format!("refs/loom/incoming/remotes/{remote}");
        let before = store.packs_before();
        let out = hardened_net(&git_dir, &fetch_args(remote, url))?;
        if !out.status.success() {
            return Err(Error::Engine {
                context: format!("fetching {remote}"),
                message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        store.wrote_packs(&before);
        let listed =
            git_out(&git_dir, &["for-each-ref", "--format=%(objectname) %(refname)", &format!("{incoming}/")])?;
        // Whether a tip still needs importing is read from the published view, not the bridge's tracking ref: a
        // fetch that died after moving the ref but before publishing must import the tip again.
        let repo = self.head()?;
        let mut report = FetchReport::default();
        let mut imported: Vec<(String, CommitId)> = vec![];
        let mut staged = vec![];
        for line in listed.lines() {
            let Some((id, name)) = line.split_once(' ') else { continue };
            staged.push((name.to_string(), id.to_string()));
            let branch = name.trim_start_matches(&format!("{incoming}/")).to_string();
            let tracking = format!("refs/remotes/{remote}/{branch}");
            let commit = CommitId::try_from_hex(id).ok_or_else(|| Error::NotFound(id.to_string()))?;
            let published = repo.view().get_git_ref(&GitRefNameBuf::from(tracking.as_str())).as_normal().cloned();
            if published.as_ref() == Some(&commit) {
                continue;
            }
            match check_new_trees(&git_dir, id)? {
                Some(problem) => {
                    let refused = format!("refs/loom/refused/remotes/{remote}/{branch}/{id}");
                    git_cmd::run(&git_dir, ["update-ref", refused.as_str(), id])?;
                    store.wrote_ref(&refused);
                    report.refused.push((branch.clone(), format!("commit {id}: {problem}; kept under {refused}")));
                }
                None => {
                    self.make_room_for(&git_dir, remote, &branch)?;
                    git_cmd::run(&git_dir, ["update-ref", tracking.as_str(), id])?;
                    store.wrote_ref(&tracking);
                    report.updated.push((branch.clone(), id.to_string()));
                    imported.push((tracking, commit));
                }
            }
        }
        // The transferred packs and every ref now naming them are durable before the staging refs go, so a power
        // cut can never leave a fetched commit, refused or not, without a ref.
        store.flush_pending()?;
        for (name, id) in &staged {
            git_cmd::run(&git_dir, ["update-ref", "-d", name.as_str(), id.as_str()])?;
        }
        kill_point("fetch.staged.dropped");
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

    /// A branch name can block another in git's ref namespace (`topic` against `topic/sub`). A kept tracking ref in
    /// the way of `branch` is moved under `refs/loom/displaced/`, never deleted.
    fn make_room_for(&self, git_dir: &Path, remote: &str, branch: &str) -> Result<()> {
        let StoreImpl::Git(store) = self.store_impl();
        let mut blocking = vec![];
        // A tracking ref named like one of the branch's parent directories.
        let parts: Vec<&str> = branch.split('/').collect();
        for depth in 1..parts.len() {
            let name = format!("refs/remotes/{remote}/{}", parts[..depth].join("/"));
            if let Some(id) = ref_value(git_dir, &name)? {
                blocking.push((name, id));
            }
        }
        // Tracking refs under a directory named like the branch.
        let under = git_out(
            git_dir,
            &["for-each-ref", "--format=%(objectname) %(refname)", &format!("refs/remotes/{remote}/{branch}/")],
        )?;
        blocking.extend(under.lines().filter_map(|l| l.split_once(' ')).map(|(id, n)| (n.to_string(), id.to_string())));
        for (name, id) in blocking {
            let displaced = format!("refs/loom/displaced/{}/{id}", name.trim_start_matches("refs/"));
            git_cmd::run(git_dir, ["update-ref", displaced.as_str(), id.as_str()])?;
            store.wrote_ref(&displaced);
            store.flush_pending()?;
            git_cmd::run(git_dir, ["update-ref", "-d", name.as_str(), id.as_str()])?;
        }
        Ok(())
    }

    /// The commit `branch` points at on `url` now, asked over the network.
    fn remote_head(&self, git_dir: &Path, url: &str, branch: &str) -> Result<Option<String>> {
        let args = ["ls-remote".to_string(), "--".into(), url.into(), format!("refs/heads/{branch}")];
        let out = hardened_net(git_dir, &args)?;
        if !out.status.success() {
            return Ok(None);
        }
        let listed = String::from_utf8_lossy(&out.stdout);
        let wanted = format!("refs/heads/{branch}");
        Ok(listed.lines().filter_map(|l| l.split_once('\t')).find(|(_, n)| *n == wanted).map(|(id, _)| id.to_string()))
    }

    /// Pushes a revision's commit to `branch` on `url`. A new branch is created only where the remote has none; an
    /// existing one is replaced only if loom vcs created it there and the remote still has the head loom vcs last
    /// published, which is also the lease. Refused before any network call for a protected branch
    /// (`ALWAYS_PROTECTED` plus `protected`), a conflicted change, the root commit, a branch someone else created or
    /// moved, and an unauthorized local remote. A replaced remote head is kept under `refs/loom/keep/<branch>/<n>`.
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
        if let Some(bad) = self.conflicted_in_history(&repo, &commit)? {
            return Err(Error::Refused(format!(
                "{branch}: commit {bad} is conflicted and would reach the remote with this push; resolve it first"
            )));
        }
        self.check_remote(url)?;
        let StoreImpl::Git(store) = self.store_impl();
        let id = commit.id().hex();
        let git_dir = self.bridge_dir();
        let tracking = format!("refs/remotes/{remote}/{branch}");
        let published_ref = format!("refs/loom/published/{remote}/{branch}");
        let published = ref_value(&git_dir, &published_ref)?;
        let seen = ref_value(&git_dir, &tracking)?;
        match (&published, &seen) {
            (None, Some(theirs)) => {
                return Err(Error::Refused(format!(
                    "{branch} exists on {remote} (at {theirs}) and loom vcs did not create it; nothing was pushed"
                )));
            }
            (Some(ours), Some(theirs)) if ours != theirs => {
                return Err(Error::Refused(format!(
                    "{branch} moved on {remote} since loom vcs pushed it (now {theirs}); nothing was pushed. \
                     Decide what to do with their work first"
                )));
            }
            _ => {}
        }
        // The head this push replaces is kept, durably, before the remote can lose it.
        let replaced = published.clone().filter(|old| *old != id);
        if let Some(old) = &replaced {
            let prefix = format!("refs/loom/keep/{branch}/");
            let kept = git_out(&git_dir, &["for-each-ref", "--format=%(objectname)", &prefix])?;
            if !kept.lines().any(|k| k == old) {
                let name = format!("{prefix}{}", kept.lines().count() + 1);
                git_cmd::run(&git_dir, ["update-ref", name.as_str(), old.as_str()])?;
                durable::sync_ref(&git_dir, &name)?;
                durable::barrier(&git_dir)?;
            }
        }
        let lease = format!("--force-with-lease=refs/heads/{branch}:{}", published.as_deref().unwrap_or(""));
        let refspec = format!("{id}:refs/heads/{branch}");
        let out = hardened_net(&git_dir, &push_args(&lease, url, &refspec))?;
        // A push that reached the remote but died before it was recorded leaves the remote at exactly this commit;
        // the retry finds it there and records it.
        if !out.status.success() && self.remote_head(&git_dir, url, branch)?.as_deref() != Some(id.as_str()) {
            let message = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if message.contains("stale info") || message.contains("rejected") {
                return Err(Error::Refused(format!(
                    "{branch} moved on {remote} since loom vcs pushed it; nothing was pushed. Fetch, then decide: \
                     {message}"
                )));
            }
            return Err(Error::Engine { context: format!("pushing {branch} to {remote}"), message });
        }
        kill_point("push.sent");
        for name in [&published_ref, &tracking] {
            git_cmd::run(&git_dir, ["update-ref", name.as_str(), id.as_str()])?;
            store.wrote_ref(name);
        }
        // Recorded in the operation log unless an earlier attempt already did; a retry completes a missing record.
        let recorded =
            repo.view().get_git_ref(&GitRefNameBuf::from(tracking.as_str())).as_normal() == Some(commit.id());
        if recorded {
            store.flush_pending()?;
        } else {
            let mut tx = repo.start_transaction();
            tx.repo_mut()
                .set_git_ref_target(&GitRefNameBuf::from(tracking.as_str()), RefTarget::normal(commit.id().clone()));
            self.commit(tx, &format!("push {branch} to {remote}"), provenance)?;
        }
        Ok(PushReport { branch: branch.to_string(), commit: id, replaced })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_shaped_like_an_option_stays_the_repository_argument() {
        let url = "--upload-pack=touch /tmp/owned";
        for args in [fetch_args("origin", url), push_args("--force-with-lease=refs/heads/b:", url, "x:refs/heads/b")] {
            let dashes = args.iter().position(|a| a == "--").expect("an end of options");
            let at = args.iter().position(|a| a == url).unwrap();
            assert_eq!(at, dashes + 1, "{args:?}");
            assert!(args[..dashes].iter().all(|a| a != url));
        }
    }

    #[test]
    fn local_paths_are_told_from_network_urls() {
        for local in ["/srv/remote.git", "relative/remote.git", "file:///srv/remote.git", "C:/remote.git"] {
            assert!(local_path(local).is_some(), "{local}");
        }
        for network in ["https://example.com/r.git", "ssh://host/r.git", "git@example.com:org/r.git", "host:r.git"] {
            assert!(local_path(network).is_none(), "{network}");
        }
    }
}
