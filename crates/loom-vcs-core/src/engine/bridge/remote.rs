//! Fetch from and push to git remotes, on the bridge only, with the hardened invocation.
//!
//! - Fetch brings every branch of a remote into `refs/remotes/<remote>/*`, with negotiation tips limited to that
//!   remote's own refs. Each tip the engine has not recorded yet has its trees checked before the engine sees it; a
//!   tip the engine cannot read is kept under `refs/loom/refused/` (one ref per refused commit) and reported. Fetch
//!   never deletes a remote-tracking ref; one that would block a new branch's name is moved under
//!   `refs/loom/displaced/`.
//! - Push sends one commit to one branch with `--force-with-lease`, under one rule: whose a remote branch is, is
//!   decided only from what this store recorded durably *before* it sent anything. Each push first writes the commit it
//!   is about to send (`refs/loom/pushing/`). A head found on the remote later, by a push or a fetch, is loom vcs's own
//!   exactly when it is the published head (`refs/loom/published/`) or one of those commits, so a push that was killed
//!   after it landed is completed, and a branch somebody else put there is never claimed.
//! - A branch loom vcs created may be rewritten until someone else pushes to it. From then on a push must contain their
//!   newest head (each is recorded under `refs/loom/foreign/`), so it only ever adds to their work. The lease is always
//!   the head the decision was made on.
//! - A push to a protected branch is refused before any network call, a push never deletes a remote branch, and the head
//!   a push replaces is kept, durably, under `refs/loom/keep/<branch>/<n>` before the push.
//! - A remote on the local disk must be a bare repository the store was told about (`authorize_local_remote`), so a
//!   push or fetch can never run git inside someone's clone.

use std::collections::HashMap;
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
    vec![
        "push".into(),
        "--porcelain".into(),
        "--no-verify".into(),
        lease.into(),
        "--".into(),
        url.into(),
        refspec.into(),
    ]
}

/// The store's own refs about one branch of one remote.
struct BranchRefs {
    tracking: String,
    /// The head this store last published.
    published: String,
    /// Commits this store was about to send and whose outcome is not recorded yet, one ref each.
    pushing: String,
    /// Heads somebody else pushed that a push of this store then built on, one ref each.
    foreign: String,
    /// Heads this store's pushes replaced, numbered.
    keep: String,
}

impl BranchRefs {
    fn new(remote: &str, branch: &str) -> Self {
        let branch_of = |kind: &str| format!("refs/loom/{kind}/{}/{}", flat(remote), flat(branch));
        Self {
            tracking: format!("refs/remotes/{remote}/{branch}"),
            published: branch_of("published"),
            pushing: format!("{}/", branch_of("pushing")),
            foreign: format!("{}/", branch_of("foreign")),
            keep: format!("refs/loom/keep/{}/", flat(branch)),
        }
    }

    fn attempts(&self, git_dir: &Path) -> Result<Vec<String>> {
        Ok(refs_under(git_dir, &self.pushing)?.into_iter().map(|(id, _)| id).collect())
    }
}

/// `topic` and `topic/sub` cannot both be refs (or files), but a remote may have one after the other, so the slash
/// becomes a character that no name `valid_branch` accepts contains.
fn flat(name: &str) -> String {
    name.replace('/', "%")
}

/// What a remote answered for the one branch of a push.
enum Answer {
    /// The branch is at the pushed commit because of this push.
    Landed,
    /// The branch already was at the pushed commit.
    AlreadyThere,
    /// Refused, with the reason; the remote is unchanged.
    Refused(String),
    /// git did not say. The push may have landed, or may still land.
    Unknown,
}

/// Reads the `--porcelain` report of a push to `branch`: `<flag>\t<from>:<to>\t<summary>`.
fn push_answer(report: &str, branch: &str) -> Answer {
    let to = format!(":refs/heads/{branch}");
    let line = report.lines().find_map(|line| {
        let (flag, rest) = line.split_once('\t')?;
        let (refs, summary) = rest.split_once('\t')?;
        refs.ends_with(&to).then_some((flag, summary))
    });
    match line {
        Some((" " | "+" | "*", _)) => Answer::Landed,
        Some(("=", _)) => Answer::AlreadyThere,
        // `[remote failure]` is the one summary that leaves the outcome open.
        Some(("!", why)) if why.starts_with("[rejected]") || why.starts_with("[remote rejected]") => {
            Answer::Refused(why.to_string())
        }
        _ => Answer::Unknown,
    }
}

/// Refs under `prefix`, as (commit, name).
fn refs_under(git_dir: &Path, prefix: &str) -> Result<Vec<(String, String)>> {
    let listed = git_out(git_dir, &["for-each-ref", "--format=%(objectname) %(refname)", prefix])?;
    Ok(listed.lines().filter_map(|l| l.split_once(' ')).map(|(id, name)| (id.to_string(), name.to_string())).collect())
}

/// Deletes every ref under `prefix`: records of pushes whose outcome is now recorded, never the only name of a commit.
fn drop_refs(git_dir: &Path, prefix: &str) -> Result<()> {
    let refs = refs_under(git_dir, prefix)?;
    refs.iter().try_for_each(|(id, name)| git_cmd::run(git_dir, ["update-ref", "-d", name, id]).map(|_| ()))
}

fn is_ancestor(git_dir: &Path, ancestor: &str, commit: &str) -> Result<bool> {
    let args = ["merge-base", "--is-ancestor", ancestor, commit];
    let out = git_cmd::command(git_dir)?.args(args).output().map_err(Error::io("running git"))?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Engine {
            context: format!("comparing {commit} with {ancestor}"),
            message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        }),
    }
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
        valid_branch(remote)?;
        self.check_remote(url)?;
        let git_dir = self.bridge_dir();
        let _lock = self.lock_remote(remote)?;
        // A killed fetch leaves its staging refs. They are taken in first: one of them may block the name of a branch
        // the remote has now, and every later transfer with it.
        let mut report = self.take_in_staged(remote, provenance)?;
        let out = hardened_net(&git_dir, &fetch_args(remote, url))?;
        if !out.status.success() {
            return Err(Error::Engine {
                context: format!("fetching {remote}"),
                message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        kill_point("fetch.transferred");
        let now = self.take_in_staged(remote, provenance)?;
        report.updated.retain(|(branch, _)| now.updated.iter().all(|(b, _)| b != branch));
        report.updated.extend(now.updated);
        report.refused.retain(|(branch, _)| now.refused.iter().all(|(b, _)| b != branch));
        report.refused.extend(now.refused);
        Ok(report)
    }

    /// Makes the branches a transfer staged under `refs/loom/incoming/` visible, then drops the staging refs.
    fn take_in_staged(&self, remote: &str, provenance: &Provenance) -> Result<FetchReport> {
        let StoreImpl::Git(store) = self.store_impl();
        let git_dir = self.bridge_dir();
        let incoming = format!("refs/loom/incoming/remotes/{remote}/");
        let staged = refs_under(&git_dir, &incoming)?;
        let mut report = FetchReport::default();
        if staged.is_empty() {
            return Ok(report);
        }
        store.adopt(&staged.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>())?;
        let by_name = |prefix: String| -> Result<HashMap<String, String>> {
            Ok(refs_under(&git_dir, &prefix)?.into_iter().map(|(id, name)| (name, id)).collect())
        };
        let tracked = by_name(format!("refs/remotes/{remote}/"))?;
        let published = by_name(format!("refs/loom/published/{}/", flat(remote)))?;
        let attempts = by_name(format!("refs/loom/pushing/{}/", flat(remote)))?;
        // Whether a tip still needs importing is read from the published view too, not the bridge's tracking ref
        // alone: a fetch that died after moving the ref but before publishing must import the tip again.
        let repo = self.head()?;
        // Tips to record, and whether this store's own push put them there.
        let mut arrived: Vec<(String, CommitId, bool)> = vec![];
        let mut settled = vec![];
        for (id, name) in &staged {
            let branch = name.trim_start_matches(&incoming).to_string();
            let refs = BranchRefs::new(remote, &branch);
            let commit = CommitId::try_from_hex(id).ok_or_else(|| Error::NotFound(id.to_string()))?;
            let landed = attempts.contains_key(&format!("{}{id}", refs.pushing));
            // The published head counts too: someone may have set the branch back to it.
            let ours = landed || published.get(&refs.published) == Some(id);
            if landed {
                git_cmd::run(&git_dir, ["update-ref", refs.published.as_str(), id])?;
                store.wrote_ref(&refs.published);
                settled.push(refs.pushing);
            }
            let visible = repo.view().get_git_ref(&GitRefNameBuf::from(refs.tracking.as_str())).as_normal().cloned();
            if visible.as_ref() == Some(&commit) && tracked.get(&refs.tracking) == Some(id) {
                continue;
            }
            if !ours && let Some(problem) = check_new_trees(&git_dir, id)? {
                let refused = format!("refs/loom/refused/remotes/{remote}/{branch}/{id}");
                git_cmd::run(&git_dir, ["update-ref", refused.as_str(), id])?;
                store.wrote_ref(&refused);
                report.refused.push((branch, format!("commit {id}: {problem}; kept under {refused}")));
                continue;
            }
            self.make_room_for(&git_dir, remote, &branch)?;
            git_cmd::run(&git_dir, ["update-ref", refs.tracking.as_str(), id])?;
            store.wrote_ref(&refs.tracking);
            report.updated.push((branch, id.clone()));
            arrived.push((refs.tracking, commit, ours));
        }
        // The transferred packs and every ref now naming them are durable before the staging refs go, so a power
        // cut can never leave a fetched commit, refused or not, without a ref.
        store.flush()?;
        for (id, name) in &staged {
            git_cmd::run(&git_dir, ["update-ref", "-d", name.as_str(), id.as_str()])?;
        }
        kill_point("fetch.staged.dropped");
        if !arrived.is_empty() {
            let theirs = || arrived.iter().filter(|(_, _, ours)| !ours).map(|(_, id, _)| id);
            store.git_backend().import_head_commits(theirs()).ctx("recording fetched commits")?;
            let writer = self.write(provenance)?;
            let mut tx = writer.head.start_transaction();
            // A commit this store pushed is in its history already, perhaps rewritten since; showing it again would
            // make its change look changed in two places.
            for id in theirs() {
                let commit = writer.head.store().get_commit(id).ctx("reading a fetched commit")?;
                block_on(tx.repo_mut().add_head(&commit)).ctx("adding a fetched commit")?;
            }
            for (tracking, id, _) in &arrived {
                let target = RefTarget::normal(id.clone());
                tx.repo_mut().set_git_ref_target(&GitRefNameBuf::from(tracking.as_str()), target);
            }
            writer.commit(tx, &format!("fetch {remote}"))?;
        }
        for pushing in settled {
            drop_refs(&git_dir, &pushing)?;
        }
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
        let under = refs_under(git_dir, &format!("refs/remotes/{remote}/{branch}/"))?;
        blocking.extend(under.into_iter().map(|(id, name)| (name, id)));
        for (name, id) in blocking {
            let displaced = format!("refs/loom/displaced/{}/{id}", name.trim_start_matches("refs/"));
            git_cmd::run(git_dir, ["update-ref", displaced.as_str(), id.as_str()])?;
            store.wrote_ref(&displaced);
            store.flush()?;
            git_cmd::run(git_dir, ["update-ref", "-d", name.as_str(), id.as_str()])?;
        }
        Ok(())
    }

    /// One fetch or push of a remote at a time: each decides from the records the other writes.
    fn lock_remote(&self, remote: &str) -> Result<std::fs::File> {
        let StoreImpl::Git(store) = self.store_impl();
        store.lock(&format!("loom-remote-{}.lock", flat(remote)))
    }

    /// The commit `branch` points at on `url` now, asked over the network.
    fn remote_head(&self, git_dir: &Path, url: &str, branch: &str) -> Result<Option<String>> {
        let args = ["ls-remote".to_string(), "--".into(), url.into(), format!("refs/heads/{branch}")];
        let out = hardened_net(git_dir, &args)?;
        if !out.status.success() {
            return Err(Error::Engine {
                context: format!("asking {url} for {branch}"),
                message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        let listed = String::from_utf8_lossy(&out.stdout);
        let wanted = format!("refs/heads/{branch}");
        Ok(listed.lines().filter_map(|l| l.split_once('\t')).find(|(_, n)| *n == wanted).map(|(id, _)| id.to_string()))
    }

    /// Pushes a revision's commit to `branch` on `url`. A new branch is created only where the remote has none. An
    /// existing one is updated only if loom vcs created it there, and once someone else has pushed to it, only with a
    /// commit that contains their newest head. The lease is the head that decision was made on. Refused before any
    /// network call for a protected branch (`ALWAYS_PROTECTED` plus `protected`), a conflicted change, the root commit,
    /// and an unauthorized local remote. A replaced remote head is kept under `refs/loom/keep/<branch>/<n>`.
    pub fn push(
        &self,
        remote: &str,
        url: &str,
        branch: &str,
        rev: &Rev<'_>,
        protected: &[&str],
        provenance: &Provenance,
    ) -> Result<PushReport> {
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
        let refs = BranchRefs::new(remote, branch);
        let _lock = self.lock_remote(remote)?;
        let attempts = refs.attempts(&git_dir)?;
        let mut published = ref_value(&git_dir, &refs.published)?;
        // The records alone do not say whose the branch is when none was published yet, or when an earlier push died
        // with its outcome unknown; then the remote is asked before anything is decided.
        if published.is_none() || !attempts.is_empty() {
            let head = self.remote_head(&git_dir, url, branch)?;
            if let Some(landed) = head.as_ref().filter(|head| attempts.contains(head)) {
                self.record_push(remote, branch, landed, provenance)?;
                published = head;
            } else if published.is_none()
                && let Some(theirs) = head.or(ref_value(&git_dir, &refs.tracking)?)
            {
                return Err(Error::Refused(format!(
                    "{branch} on {remote} (at {theirs}) was pushed by someone else and loom vcs did not create it; \
                     nothing was pushed"
                )));
            }
        }
        // The head the remote should have: the published one, unless a fetch saw that someone else moved the branch.
        let moved = ref_value(&git_dir, &refs.tracking)?.filter(|seen| published.as_ref() != Some(seen));
        let moved = moved.filter(|_| published.is_some());
        let dropped = match (&moved, &published) {
            (Some(theirs), _) => (!is_ancestor(&git_dir, theirs, &id)?).then(|| theirs.clone()),
            // loom vcs published since: their heads count for as long as the published one holds them.
            (None, Some(ours)) => {
                let (merged, missing) = (format!("--merged={ours}"), format!("--no-merged={id}"));
                let args = ["for-each-ref", "--count=1", "--format=%(objectname)", &merged, &missing, &refs.foreign];
                Some(git_out(&git_dir, &args)?).filter(|found| !found.is_empty())
            }
            (None, None) => None,
        };
        if let Some(theirs) = dropped {
            return Err(Error::Refused(format!(
                "{branch} moved on {remote}: someone else pushed {theirs} and {id} does not contain it; nothing was \
                 pushed. Put the change on top of their commit, then push"
            )));
        }
        let expected = moved.clone().or(published);
        let replaced = expected.clone().filter(|old| *old != id);

        // Durable before anything is sent: the head this push replaces, someone else's head it builds on, and the
        // commit it is about to send.
        let mut records = vec![];
        if let Some(old) = &replaced {
            let kept = refs_under(&git_dir, &refs.keep)?;
            if !kept.iter().any(|(k, _)| k == old) {
                records.push((format!("{}{}", refs.keep, kept.len() + 1), old.clone()));
            }
        }
        records.extend(moved.map(|theirs| (format!("{}{theirs}", refs.foreign), theirs)));
        let attempt = format!("{}{id}", refs.pushing);
        records.push((attempt.clone(), id.clone()));
        for (name, commit) in &records {
            git_cmd::run(&git_dir, ["update-ref", name.as_str(), commit.as_str()])?;
            store.wrote_ref(name);
        }
        store.flush()?;
        kill_point("push.intended");

        let lease = format!("--force-with-lease=refs/heads/{branch}:{}", expected.as_deref().unwrap_or(""));
        let refspec = format!("{id}:refs/heads/{branch}");
        let out = hardened_net(&git_dir, &push_args(&lease, url, &refspec))?;
        let refusal = match push_answer(&String::from_utf8_lossy(&out.stdout), branch) {
            Answer::Landed => None,
            Answer::AlreadyThere if expected.as_ref() == Some(&id) => None,
            Answer::AlreadyThere => Some(format!("{branch} moved on {remote}: someone else already put it at {id}")),
            Answer::Refused(why) if why.contains("stale info") => {
                Some(format!("{branch} moved on {remote} since loom vcs last saw it; fetch, then decide"))
            }
            Answer::Refused(why) => Some(format!("{remote} refused {branch}: {why}")),
            // The record of the attempt stays: the next push or fetch finds out whether it landed.
            Answer::Unknown => {
                let message = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err(Error::Engine { context: format!("pushing {branch} to {remote}"), message });
            }
        };
        if let Some(refusal) = refusal {
            // This push put nothing there, so finding its commit there later proves nothing. An earlier attempt with
            // the same commit may still land, and keeps its record.
            if !attempts.contains(&id) {
                git_cmd::run(&git_dir, ["update-ref", "-d", attempt.as_str(), id.as_str()])?;
            }
            return Err(Error::Refused(format!("{refusal}; nothing was pushed")));
        }
        kill_point("push.sent");
        self.record_push(remote, branch, &id, provenance)?;
        Ok(PushReport { branch: branch.to_string(), commit: id, replaced })
    }

    /// Records that this store's push put `id` on `branch`: the published head, the tracking ref and the operation
    /// log. Runs again after a crash at any step; only then do the records of the attempts go.
    fn record_push(&self, remote: &str, branch: &str, id: &str, provenance: &Provenance) -> Result<()> {
        let StoreImpl::Git(store) = self.store_impl();
        let git_dir = self.bridge_dir();
        let refs = BranchRefs::new(remote, branch);
        self.make_room_for(&git_dir, remote, branch)?;
        for name in [&refs.published, &refs.tracking] {
            git_cmd::run(&git_dir, ["update-ref", name.as_str(), id])?;
            store.wrote_ref(name);
        }
        let writer = self.write(provenance)?;
        let commit = CommitId::try_from_hex(id).ok_or_else(|| Error::NotFound(id.to_string()))?;
        let tracking = GitRefNameBuf::from(refs.tracking.as_str());
        if writer.head.view().get_git_ref(&tracking).as_normal() == Some(&commit) {
            store.flush()?;
        } else {
            let mut tx = writer.head.start_transaction();
            tx.repo_mut().set_git_ref_target(&tracking, RefTarget::normal(commit));
            writer.commit(tx, &format!("push {branch} to {remote}"))?;
        }
        kill_point("push.recorded");
        drop_refs(&git_dir, &refs.pushing)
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
    fn only_a_definite_answer_about_this_branch_settles_a_push() {
        let answer = |line: &str| push_answer(&format!("To /srv/r.git\n{line}\nDone\n"), "topic");
        for landed in
            ["*\tab:refs/heads/topic\t[new branch]", " \tab:refs/heads/topic\t1..2", "+\tab:refs/heads/topic\t1...2"]
        {
            assert!(matches!(answer(landed), Answer::Landed), "{landed}");
        }
        assert!(matches!(answer("=\tab:refs/heads/topic\t[up to date]"), Answer::AlreadyThere));
        for refused in ["[rejected] (stale info)", "[remote rejected] (pre-receive hook declined)"] {
            assert!(matches!(answer(&format!("!\tab:refs/heads/topic\t{refused}")), Answer::Refused(_)), "{refused}");
        }
        for open in [
            "!\tab:refs/heads/topic\t[remote failure] (remote failed to report status)",
            "",
            "*\tab:refs/heads/other\tx",
        ] {
            assert!(matches!(answer(open), Answer::Unknown), "{open}");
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
