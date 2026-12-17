//! Fetch from and push to git remotes, on the bridge only, with the hardened invocation.
//!
//! A push reads the remote branch, then sends one commit to it, leased on what it read:
//!
//! 1. The branch is not there: it is created.
//! 2. The commit contains the branch's head: it is sent, whoever made the branch.
//! 3. Anything else drops commits from the branch. That is allowed only when the head is the one this store last put
//!    there, and this store wrote every commit that goes: whatever someone else pushed in between is never dropped. The
//!    old head is kept.
//!
//! For each branch of each remote address the store records, as refs under `refs/loom-vcs/pushes/<remote>/<branch>/`:
//!
//! - `sent`: the last head it knows it put there.
//! - `sending`: what it was about to send. It is found to have landed, after a crash, by being the head.
//! - `theirs`: the last head someone else put there and this store built on, which may be a commit this store wrote.
//!
//! Protected branches are refused before any network call, and a remote branch is never deleted. A fetch never drops a
//! tracking ref, and a branch it cannot take in is kept under `refs/loom-vcs/refused/` and reported, without holding up
//! the others. A remote on this disk must be a bare repository the store was told about (`authorize_local_remote`), so
//! git never runs inside someone's clone.

use std::path::{Path, PathBuf};

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{GitRefName, GitRefNameBuf};
use jj_lib::repo::Repo as _;

use crate::engine::model::{Provenance, Repo, Rev, block_on};
use crate::engine::store_git::durable;
use crate::engine::store_git::import_check::check_new_trees;
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;
use crate::git_cmd;

/// Branches loom-vcs never pushes to, whatever the caller asks.
pub const ALWAYS_PROTECTED: &[&str] = &["main", "master", "trunk", "release", "desktop-app"];

/// Bare repositories on this disk the store may fetch from and push to, one canonical path per line.
const LOCAL_REMOTES_FILE: &str = "local-remotes";

/// What a fetch brought.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchReport {
    /// Remote branches and the commit each now points at, for every branch that moved or appeared.
    pub updated: Vec<(String, String)>,
    /// Remote branches loom-vcs cannot take in, each with the reason; kept in git form.
    pub refused: Vec<(String, String)>,
}

/// What a push did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushReport {
    pub branch: String,
    pub commit: String,
    /// The commit the remote branch was at before, if it was another one. When the push dropped it, it is kept under
    /// `refs/loom-vcs/keep/<branch>/`.
    pub replaced: Option<String>,
}

/// A remote whose URL passed every check, and what git is given for it.
struct Remote<'a> {
    name: &'a str,
    address: String,
}

impl Remote<'_> {
    fn tracking(&self, branch: &[u8]) -> String {
        format!("refs/remotes/{}/{}", key(self.name.as_bytes()), key(branch))
    }

    /// The name of a branch's tracking ref in the store's view, where no two names can be in each other's way.
    fn view_name(&self, branch: &str) -> GitRefNameBuf {
        format!("refs/remotes/{}/{branch}", self.name).into()
    }

    /// What this store recorded of its pushes to `branch` is under this.
    fn pushes(&self, branch: &str) -> String {
        format!("refs/loom-vcs/pushes/{}/{}/", key(self.address.as_bytes()), key(branch.as_bytes()))
    }

    /// git repeats the address in its messages, which end up in logs and in front of people.
    fn failed(&self, what: String, stderr: &[u8]) -> Error {
        let message = String::from_utf8_lossy(stderr).trim().replace(&self.address, self.name);
        Error::Engine { context: what, message }
    }
}

/// A name as one component of a ref. Distinct names stay distinct files where case does not count, `topic` and
/// `topic/sub` fit side by side, and no length or byte is refused.
fn key(name: &[u8]) -> String {
    let mut out = String::new();
    for byte in name {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => out.push(*byte as char),
            _ => out.push_str(&format!("%{byte:02x}")),
        }
    }
    if out.len() <= 200 {
        return out;
    }
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(name);
    format!("%-{}", hasher.try_finalize().expect("a hash of a short name"))
}

fn valid_branch(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.ends_with('/')
        && !name.ends_with(".lock")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c));
    if ok { Ok(()) } else { Err(Error::Refused(format!("{name:?} is not a branch name loom-vcs pushes"))) }
}

/// Whether a URL may hold what only its owner may know: a login other than a plain user name of ssh, a query or a
/// fragment.
fn carries_credentials(url: &str) -> bool {
    let (scheme, rest) = url.split_once("://").unwrap_or(("ssh", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let login = authority.rsplit_once('@').map(|(login, _)| login);
    login.is_some_and(|login| !scheme.contains("ssh") || login.contains(':'))
        || (local_path(url).is_none() && rest.contains(['?', '#']))
}

/// The path of a remote on this disk, or `None` for a network URL (`scheme://...` or scp-like `host:path`).
fn local_path(url: &str) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        // As git reads it: a plain path is taken as it is, a URL is not.
        return Some(PathBuf::from(percent_decoded(rest)));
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

fn percent_decoded(text: &str) -> String {
    let hex = |at: usize| text.get(at..at + 2).and_then(|two| u8::from_str_radix(two, 16).ok());
    let (mut out, mut at) = (vec![], 0);
    while let Some(byte) = text.as_bytes().get(at) {
        let code = if *byte == b'%' { hex(at + 1) } else { None };
        out.push(code.unwrap_or(*byte));
        at += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The bare repository that git opens when it is given `path`.
fn bare_repository(path: &Path) -> Result<PathBuf> {
    let not_bare = |why: &str| Error::Refused(format!("{} is not {why}", path.display()));
    let repo = gix::open_opts(path, gix::open::Options::isolated())
        .map_err(|e| not_bare(&format!("a git repository: {e}")))?;
    if !repo.is_bare() {
        return Err(not_bare("a bare repository; loom-vcs pushes only to bare remotes"));
    }
    // Not `path`: where that holds a `.git`, both gix and git open the `.git`.
    let found = repo.git_dir().canonicalize().map_err(Error::io(path.display()))?;
    // git does not take the form Windows resolves a path to.
    #[cfg(windows)]
    let found = found.to_str().and_then(|p| p.strip_prefix(r"\\?\")).map(PathBuf::from).unwrap_or(found);
    Ok(found)
}

/// The arguments of a fetch of the commits named on standard input. `--` keeps a URL that looks like an option a URL.
fn fetch_args(remote: &Remote<'_>) -> Vec<String> {
    let tips = format!("--negotiation-tip={}*", remote.tracking(b""));
    let mut args = ["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", "--stdin"].map(String::from).to_vec();
    args.extend([tips, "--".into(), remote.address.clone()]);
    args
}

/// The arguments of a leased push. `--` keeps a URL that looks like an option a URL.
fn push_args(remote: &Remote<'_>, branch: &str, expected: Option<&CommitId>, id: &CommitId) -> Vec<String> {
    let expected = expected.map(|id| id.hex()).unwrap_or_default();
    let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
    let refspec = format!("{}:refs/heads/{branch}", id.hex());
    let mut args = ["push", "--porcelain", "--no-verify"].map(String::from).to_vec();
    args.extend([lease, "--".into(), remote.address.clone(), refspec]);
    args
}

/// What a remote answered for the one branch of a push.
enum Answer {
    /// This push put the branch at the pushed commit.
    Landed,
    /// The branch was there when the push arrived: someone else put it there.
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

impl Repo {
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
        let path = bare_repository(path)?;
        let mut known = self.local_remotes()?;
        if !known.contains(&path) {
            known.push(path);
            let text: String = known.iter().map(|p| format!("{}\n", p.display())).collect();
            durable::write_atomic(&self.root().join(LOCAL_REMOTES_FILE), text.as_bytes())?;
        }
        Ok(())
    }

    /// Checks a remote's name and URL. No message repeats the URL.
    fn remote<'a>(&self, name: &'a str, url: &str) -> Result<Remote<'a>> {
        valid_branch(name)?;
        if name.contains('/') {
            return Err(Error::Refused(format!("{name:?} is not a name for a remote")));
        }
        if carries_credentials(url) {
            return Err(Error::Refused(format!(
                "the URL of {name} carries credentials, or a query or fragment that may hold some. git would show them \
                 to every process; take them out of it"
            )));
        }
        let address = match local_path(url) {
            None => url.to_string(),
            Some(path) => {
                let known = self.local_remotes()?;
                let path = bare_repository(&path).ok().filter(|path| known.contains(path));
                let path = path.and_then(|path| path.into_os_string().into_string().ok());
                path.ok_or_else(|| {
                    Error::Refused(format!(
                        "{name} is a repository on this disk that was not authorized as a bare remote; nothing was sent"
                    ))
                })?
            }
        };
        Ok(Remote { name, address })
    }

    /// The branches of `remote` that match `pattern`, and where each is now, asked over the network.
    fn remote_branches(&self, remote: &Remote<'_>, pattern: &str) -> Result<Vec<(Vec<u8>, CommitId)>> {
        let pattern = format!("refs/heads/{pattern}");
        let out = git_cmd::attempt(self.git_store().git_dir(), ["ls-remote", "--", &remote.address, &pattern], b"")?;
        if !out.status.success() {
            return Err(remote.failed(format!("asking {} for its branches", remote.name), &out.stderr));
        }
        let branch = |line: &[u8]| {
            let tab = line.iter().position(|b| *b == b'\t')?;
            let id = CommitId::try_from_hex(std::str::from_utf8(&line[..tab]).ok()?)?;
            Some((line[tab + 1..].strip_prefix(b"refs/heads/")?.to_vec(), id))
        };
        Ok(out.stdout.split(|b| *b == b'\n').filter_map(branch).collect())
    }

    /// Fetches every branch of `url`. Each that moved becomes visible as the git ref `refs/remotes/<remote>/<branch>`,
    /// so the operation log records it; one loom-vcs cannot take in is kept under `refs/loom-vcs/refused/` and
    /// reported. A branch gone from the remote keeps its ref.
    pub fn fetch(&self, remote: &str, url: &str, provenance: &Provenance) -> Result<FetchReport> {
        let remote = self.remote(remote, url)?;
        let store = self.git_store();
        let _lock = store.lock(&lock_name(&remote))?;
        let mut moved = self.remote_branches(&remote, "*")?;
        let repo = self.head()?;
        let seen = |name: &GitRefName| repo.view().get_git_ref(name).as_normal().cloned();
        moved.retain(|(branch, id)| {
            !std::str::from_utf8(branch).is_ok_and(|branch| seen(&remote.view_name(branch)).as_ref() == Some(id))
        });
        let mut report = FetchReport::default();
        if moved.is_empty() {
            return Ok(report);
        }
        // Asked for by id, so nothing the remote calls its branches reaches the store before it was looked at.
        let ids: Vec<CommitId> = moved.iter().map(|(_, id)| id.clone()).collect();
        let wanted: String = ids.iter().map(|id| format!("{}\n", id.hex())).collect();
        let out = git_cmd::attempt(store.git_dir(), fetch_args(&remote), wanted.as_bytes())?;
        if !out.status.success() {
            return Err(remote.failed(format!("fetching {}", remote.name), &out.stderr));
        }
        kill_point("fetch.transferred");

        let (mut refs, mut arrived) = (vec![], vec![]);
        for (branch, id) in moved {
            let hex = id.hex();
            let name = String::from_utf8_lossy(&branch).into_owned();
            let problem = match std::str::from_utf8(&branch) {
                Ok(_) => check_new_trees(store.git_dir(), &hex)?,
                Err(_) => Some("the branch name is not UTF-8".to_string()),
            };
            if let Some(problem) = problem {
                let kept =
                    format!("refs/loom-vcs/refused/{}/{hex}", remote.tracking(&branch).trim_start_matches("refs/"));
                report.refused.push((name, format!("commit {hex}: {problem}; kept under {kept}")));
                refs.push((kept, hex));
            } else {
                refs.push((remote.tracking(&branch), hex.clone()));
                report.updated.push((name.clone(), hex));
                arrived.push((name, id));
            }
        }
        store.set_refs(&refs)?;
        kill_point("fetch.named");
        if arrived.is_empty() {
            return Ok(report);
        }
        // A commit this store wrote is in its history already, perhaps rewritten since; showing it again would make its
        // change look changed in two places.
        let mut theirs = vec![];
        for (_, id) in &arrived {
            if !store.wrote(id)? {
                theirs.push(id.clone());
            }
        }
        store.keep_imported(&theirs)?;
        let writer = self.write(provenance)?;
        let mut tx = writer.head.start_transaction();
        for id in &theirs {
            let commit = writer.head.store().get_commit(id).ctx("reading a fetched commit")?;
            block_on(tx.repo_mut().add_head(&commit)).ctx("adding a fetched commit")?;
        }
        for (branch, id) in arrived {
            tx.repo_mut().set_git_ref_target(&remote.view_name(&branch), RefTarget::normal(id));
        }
        writer.commit(tx, &format!("fetch {}", remote.name))?;
        Ok(report)
    }

    /// Pushes a revision's commit to `branch` on `url`, under the rules at the top of this module. Refused before any
    /// network call for a protected branch (`ALWAYS_PROTECTED` plus `protected`), a conflicted change, the root commit,
    /// and an unauthorized local remote.
    pub fn push(
        &self,
        remote: &str,
        url: &str,
        branch: &str,
        rev: &Rev<'_>,
        protected: &[&str],
        provenance: &Provenance,
    ) -> Result<PushReport> {
        valid_branch(branch)?;
        if ALWAYS_PROTECTED.contains(&branch) || protected.contains(&branch) {
            return Err(Error::Refused(format!("{branch} is protected: loom-vcs never pushes to it")));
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
        self.check_on_disk(&repo, &commit)?;
        let remote = self.remote(remote, url)?;
        let store = self.git_store();
        let id = commit.id();
        let _lock = store.lock(&lock_name(&remote))?;
        let heads = self.remote_branches(&remote, branch)?;
        let head = heads.into_iter().find(|(name, _)| name == branch.as_bytes()).map(|(_, head)| head);
        let pushes = remote.pushes(branch);
        let record = store.refs(&pushes)?;
        let mut ours = [record.get("sent"), record.get("sending")].contains(&head.as_ref());
        if head.as_ref() != Some(id) {
            let mut refs = vec![(format!("{pushes}sending"), id.hex())];
            if let Some(old) = &head {
                if self.drops_own_commits(&remote, branch, old, id, ours, record.get("theirs"))? {
                    refs.push((format!("refs/loom-vcs/keep/{}/{}", key(branch.as_bytes()), old.hex()), old.hex()));
                }
                refs.push((format!("{pushes}{}", if ours { "sent" } else { "theirs" }), old.hex()));
            }
            store.set_refs(&refs)?;
            kill_point("push.intended");
            ours = self.send(&remote, branch, head.as_ref(), id)?;
            kill_point("push.sent");
        }
        let mut refs = vec![(remote.tracking(branch.as_bytes()), id.hex())];
        refs.extend(ours.then(|| (format!("{pushes}sent"), id.hex())));
        store.set_refs(&refs)?;
        let (writer, tracking) = (self.write(provenance)?, remote.view_name(branch));
        if writer.head.view().get_git_ref(&tracking).as_normal() != Some(id) {
            let mut tx = writer.head.start_transaction();
            tx.repo_mut().set_git_ref_target(&tracking, RefTarget::normal(id.clone()));
            writer.commit(tx, &format!("push {branch} to {}", remote.name))?;
        }
        let replaced = head.filter(|old| old != id).map(|old| old.hex());
        Ok(PushReport { branch: branch.to_string(), commit: id.hex(), replaced })
    }

    /// Whether replacing `old` with `new` on a remote branch takes commits off it. An error when any of them may be
    /// someone else's: `ours` says whether this store put `old` there, `theirs` is the last head someone else put
    /// there.
    fn drops_own_commits(
        &self,
        remote: &Remote<'_>,
        branch: &str,
        old: &CommitId,
        new: &CommitId,
        ours: bool,
        theirs: Option<&CommitId>,
    ) -> Result<bool> {
        let store = self.git_store();
        let refuse = |why: String| {
            Err(Error::Refused(format!(
                "{branch} on {} {why}; nothing was pushed. Fetch, then put the change on top of it",
                remote.name
            )))
        };
        let Ok(out) = git_cmd::run(store.git_dir(), ["rev-list", &old.hex(), "--not", &new.hex()]) else {
            return refuse(format!("is at {old}, which this store does not have"));
        };
        let dropped: Vec<_> = String::from_utf8_lossy(&out.stdout).lines().filter_map(CommitId::try_from_hex).collect();
        if dropped.is_empty() {
            return Ok(false);
        }
        if !ours {
            return refuse(format!("is at {old}, which someone else put there and {new} does not contain"));
        }
        let mut foreign = vec![];
        for id in dropped {
            if theirs == Some(&id) || !store.wrote(&id)? {
                foreign.push(id.hex());
            }
        }
        if foreign.is_empty() {
            return Ok(true);
        }
        let more = foreign.len().saturating_sub(5);
        foreign.truncate(5);
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        refuse(format!("holds commits of someone else, which {new} does not contain: {}{more}", foreign.join(", ")))
    }

    /// Sends `id` to `branch`. Returns whether this put it there.
    fn send(&self, remote: &Remote<'_>, branch: &str, expected: Option<&CommitId>, id: &CommitId) -> Result<bool> {
        let store = self.git_store();
        let out = git_cmd::attempt(store.git_dir(), push_args(remote, branch, expected, id), b"")?;
        let name = remote.name;
        let answer = push_answer(&String::from_utf8_lossy(&out.stdout), branch);
        if let Answer::AlreadyThere | Answer::Refused(_) = answer {
            // Finding the commit there later would prove nothing.
            store.drop_ref(&format!("{}sending", remote.pushes(branch)))?;
        }
        match answer {
            Answer::Landed => Ok(true),
            Answer::AlreadyThere => Ok(false),
            Answer::Refused(why) if why.contains("stale info") => Err(Error::Refused(format!(
                "{branch} moved on {name} during the push; nothing was pushed. Fetch, then push again"
            ))),
            Answer::Refused(why) => Err(Error::Refused(format!("{name} refused {branch}: {why}; nothing was pushed"))),
            // It may have landed or still land. The next push finds out by asking for the branch.
            Answer::Unknown => Err(remote.failed(format!("pushing {branch} to {name}"), &out.stderr)),
        }
    }
}

/// One fetch or push of a remote at a time: each moves the refs the other reads.
fn lock_name(remote: &Remote<'_>) -> String {
    format!("loom-vcs-remote-{}.lock", key(remote.name.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_shaped_like_an_option_stays_the_repository_argument() {
        let url = "--upload-pack=touch /tmp/owned";
        let remote = Remote { name: "origin", address: url.into() };
        for args in [fetch_args(&remote), push_args(&remote, "b", None, &CommitId::from_bytes(&[1; 20]))] {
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
        assert_eq!(local_path("file:///srv/team%20repo%zz%").unwrap(), Path::new("/srv/team repo%zz%"));
        assert_eq!(local_path("/srv/team%20repo").unwrap(), Path::new("/srv/team%20repo"));
    }

    #[test]
    fn a_url_with_a_secret_in_it_is_told_from_one_without() {
        for secret in [
            "https://token@example.com/r.git",
            "https://user:token@example.com/r.git",
            "http://user:@example.com/r.git",
            "ssh://user:word@example.com/r.git",
            "user:word@example.com:r.git",
            "https://example.com/r.git?token=x",
            "https://example.com/r.git#token=x",
            "ssh://git@example.com/r.git?token=x",
            "ssh://git@example.com/r.git#x",
            "git@example.com:org/r.git?token=x",
        ] {
            assert!(carries_credentials(secret), "{secret}");
        }
        for plain in [
            "https://example.com/r.git",
            "https://example.com/@scope/r.git",
            "ssh://git@example.com/r.git",
            "git@example.com:org/r.git",
            "/srv/a@b/r.git",
            "/srv/a?b#c/r.git",
            "file:///srv/a@b/r.git",
        ] {
            assert!(!carries_credentials(plain), "{plain}");
        }
    }

    #[test]
    fn names_stay_apart_as_refs() {
        let long = "x".repeat(300);
        let names: [&[u8]; 9] =
            [b"topic", b"Topic", b"topic/sub", b"topic%2fsub", b"caf\xe9", b"caf\xe8", b"a.b", long.as_bytes(), b"-"];
        let keys: std::collections::BTreeSet<String> = names.iter().map(|n| key(n).to_lowercase()).collect();
        assert_eq!(keys.len(), names.len());
        assert!(keys.iter().all(|k| k.len() <= 200 && !k.contains(['/', '.'])), "{keys:?}");
        assert_eq!(key(b"topic"), "topic");
    }
}
