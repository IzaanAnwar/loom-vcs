//! A fake GitHub for automated tests: one loopback origin that serves bare repositories over git's smart HTTP
//! protocol, the way GitHub serves `https://github.com/<owner>/<name>.git`, and the REST API under `/api/v3`, the way
//! GitHub Enterprise Server does.
//!
//! It serves the REST calls loom-vcs makes (create, read, list, update and retarget pull requests; comment on them;
//! merge them as a merge commit, a squash or a rebase; "Update branch"; delete a branch), and does to the bare
//! repository what GitHub would do: the same merge, squash and rebase commits, auto-deleting merged branches when the
//! repository says so, retargeting pull requests whose base was merged and deleted, closing pull requests whose base
//! was deleted unmerged, and rebasing a native stack after part of it lands. It can ask for a token on the API and a
//! password on git, as GitHub does, and records which credentials each request carried, so a test can tell which
//! reached the API and which reached git.
//!
//! Every git command runs with system and global configuration ignored and a fixed clock, so results are the same on
//! every machine. Nothing here ever talks to the network beyond loopback.

use std::collections::BTreeMap;
use std::io::{BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_vcs_fixtures::http::{Request, basic_login, http_backend, read_request};
use serde_json::{Value, json};

const BOT_NAME: &str = "GitHub";
const BOT_EMAIL: &str = "noreply@github.com";
/// Where the REST API lives on the origin, as on GitHub Enterprise Server.
const API_PREFIX: &str = "/api/v3";
/// How long either side of a connection may stay silent. A client or a fake stuck longer fails the test with what it
/// waited on, never hangs it.
const IDLE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "merge" => Some(Self::Merge),
            "squash" => Some(Self::Squash),
            "rebase" => Some(Self::Rebase),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub head: String,
    pub base: String,
    pub draft: bool,
    pub open: bool,
    pub merged: bool,
    pub merge_commit_sha: Option<String>,
    pub merge_method: Option<MergeMethod>,
}

/// A comment on a pull request's conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comment {
    pub id: u64,
    pub body: String,
}

/// Which side of the origin a request reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Api,
    Git,
}

/// One request as it arrived: what it asked for and the `Authorization` header it carried, as sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub surface: Surface,
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
}

struct RepoState {
    bare: PathBuf,
    prs: Vec<PullRequest>,
    comments: BTreeMap<u64, Vec<Comment>>,
    delete_branch_on_merge: bool,
    /// Native stacks: pull request numbers, bottom first.
    stacks: Vec<Vec<u64>>,
}

impl RepoState {
    fn new(bare: &Path) -> Self {
        Self {
            bare: bare.to_path_buf(),
            prs: vec![],
            comments: BTreeMap::new(),
            delete_branch_on_merge: false,
            stacks: vec![],
        }
    }
}

#[derive(Default)]
struct State {
    repos: BTreeMap<String, RepoState>,
    /// Seconds since the epoch for the next commit GitHub writes.
    clock: i64,
    /// Where `<owner>/<name>.git` is found for a repository nobody added.
    root: Option<PathBuf>,
    api_token: Option<String>,
    git_password: Option<String>,
    seen: Vec<Seen>,
    next_comment: u64,
    /// `http://127.0.0.1:<port>`, for the web links the API answers with.
    origin: String,
}

impl State {
    /// The repository `owner/name`, found under the root the first time it is asked for.
    fn repo(&mut self, full_name: &str) -> Option<&mut RepoState> {
        if !self.repos.contains_key(full_name)
            && let Some(bare) = self.root.as_ref().map(|root| root.join(format!("{full_name}.git")))
            && bare.join("HEAD").is_file()
        {
            self.repos.insert(full_name.to_string(), RepoState::new(&bare));
        }
        self.repos.get_mut(full_name)
    }
}

/// An error GitHub would answer with: an HTTP status and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

fn err(status: u16, message: impl Into<String>) -> ApiError {
    ApiError { status, message: message.into() }
}

type ApiResult<T> = Result<T, ApiError>;

pub struct FakeGitHub {
    state: Arc<Mutex<State>>,
    addr: std::net::SocketAddr,
}

impl Default for FakeGitHub {
    fn default() -> Self {
        Self::start()
    }
}

impl FakeGitHub {
    /// Starts the server on a free loopback port. It stops when the test process ends.
    pub fn start() -> Self {
        Self::listen(TcpListener::bind("127.0.0.1:0").expect("binding the fake GitHub"))
    }

    /// Serves on `listener`, which must be bound to a loopback address.
    pub fn listen(listener: TcpListener) -> Self {
        let addr = listener.local_addr().expect("local address");
        assert!(addr.ip().is_loopback(), "the fake GitHub serves only this machine");
        let origin = format!("http://{addr}");
        let state = Arc::new(Mutex::new(State { clock: 1_700_100_000, next_comment: 1, origin, ..State::default() }));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = shared.clone();
                std::thread::spawn(move || {
                    let _ignored = serve(stream, &state);
                });
            }
        });
        Self { state, addr }
    }

    /// The origin, as `http://127.0.0.1:<port>`.
    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// The API base URL, to use in place of `https://api.github.com`.
    pub fn api_url(&self) -> String {
        format!("{}{API_PREFIX}", self.origin())
    }

    /// The URL git clones `owner/name` from.
    pub fn git_url(&self, full_name: &str) -> String {
        format!("{}/{full_name}.git", self.origin())
    }

    /// Registers `owner/name` backed by the bare repository at `bare`.
    pub fn add_repo(&self, full_name: &str, bare: &Path) {
        self.lock().repos.insert(full_name.to_string(), RepoState::new(bare));
    }

    /// Serves `<root>/<owner>/<name>.git` as `owner/name` for any repository not added by name.
    pub fn serve_root(&self, root: &Path) {
        self.lock().root = Some(root.to_path_buf());
    }

    /// From now on every API request needs `Authorization: Bearer <token>` (or GitHub's older `token <token>`).
    pub fn require_token(&self, token: &str) {
        self.lock().api_token = Some(token.to_string());
    }

    /// From now on every git request needs a login with this password; any user name is taken, as GitHub does for
    /// tokens.
    pub fn require_git_password(&self, password: &str) {
        self.lock().git_password = Some(password.to_string());
    }

    /// Every request so far, in arrival order.
    pub fn seen(&self) -> Vec<Seen> {
        self.lock().seen.clone()
    }

    /// The comments on pull request `number`, oldest first.
    pub fn comments(&self, repo: &str, number: u64) -> Vec<Comment> {
        self.lock().repos[repo].comments.get(&number).cloned().unwrap_or_default()
    }

    /// GitHub's "Automatically delete head branches" repository setting.
    pub fn set_delete_branch_on_merge(&self, repo: &str, on: bool) {
        self.lock().repos.get_mut(repo).expect("known repo").delete_branch_on_merge = on;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("fake GitHub state")
    }

    pub fn pr(&self, repo: &str, number: u64) -> PullRequest {
        self.lock().repos[repo].prs.iter().find(|p| p.number == number).cloned().expect("known pull request")
    }

    pub fn prs(&self, repo: &str) -> Vec<PullRequest> {
        self.lock().repos[repo].prs.clone()
    }

    pub fn create_pr(&self, repo: &str, title: &str, head: &str, base: &str) -> ApiResult<PullRequest> {
        create_pr(&mut self.lock(), repo, title, "", head, base, false)
    }

    pub fn merge(&self, repo: &str, number: u64, method: MergeMethod) -> ApiResult<String> {
        merge(&mut self.lock(), repo, number, method, None)
    }

    pub fn update_branch(&self, repo: &str, number: u64) -> ApiResult<String> {
        update_branch(&mut self.lock(), repo, number)
    }

    pub fn retarget(&self, repo: &str, number: u64, base: &str) -> ApiResult<PullRequest> {
        retarget(&mut self.lock(), repo, number, base)
    }

    pub fn delete_branch(&self, repo: &str, branch: &str) -> ApiResult<()> {
        delete_branch(&mut self.lock(), repo, branch)
    }

    /// Registers a native stack (GitHub stacked pull requests), bottom first. GitHub rebases it after partial merges.
    pub fn create_stack(&self, repo: &str, numbers: &[u64]) {
        self.lock().repos.get_mut(repo).expect("known repo").stacks.push(numbers.to_vec());
    }

    /// The commit a branch points at in the fake's repository.
    pub fn branch_sha(&self, repo: &str, branch: &str) -> Option<String> {
        let state = self.lock();
        rev_parse(&state.repos[repo].bare, &format!("refs/heads/{branch}"))
    }

    /// Sends one API request (`path` under the API prefix) and returns the status and JSON body (an HTTP client for
    /// tests). It carries the token the API requires, if any.
    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let mut stream = TcpStream::connect_timeout(&self.addr, IDLE).expect("connecting to the fake GitHub");
        stream.set_read_timeout(Some(IDLE)).expect("bounding the wait for the fake GitHub's answer");
        stream.set_write_timeout(Some(IDLE)).expect("bounding the wait to send to the fake GitHub");
        let payload = body.map(Value::to_string).unwrap_or_default();
        let token = self.lock().api_token.clone();
        let authorization = token.map(|token| format!("Authorization: Bearer {token}\r\n")).unwrap_or_default();
        write!(
            stream,
            "{method} {API_PREFIX}{path} HTTP/1.1\r\nHost: {}\r\n{authorization}Accept: application/vnd.github+json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            self.addr,
            payload.len()
        )
        .expect("sending the request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("reading the fake GitHub's answer within the idle limit");
        let (head, body) = response.split_once("\r\n\r\n").unwrap_or((&response, ""));
        let status = head.split_whitespace().nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }
}

// ---- git on the bare repository ----

fn git(bare: &Path, clock: i64, args: &[&str], stdin: Option<&str>) -> Result<String, String> {
    git_env(bare, clock, args, stdin, &[])
}

fn git_env(
    bare: &Path,
    clock: i64,
    args: &[&str],
    stdin: Option<&str>,
    env: &[(&str, &str)],
) -> Result<String, String> {
    let date = format!("{clock} +0000");
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(bare)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
        .env("GIT_COMMITTER_NAME", BOT_NAME)
        .env("GIT_COMMITTER_EMAIL", BOT_EMAIL)
        .env("GIT_COMMITTER_DATE", &date)
        .env("GIT_AUTHOR_DATE", &date)
        .envs(env.iter().copied())
        .stdin(if stdin.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    if let Some(input) = stdin {
        child.stdin.take().expect("stdin").write_all(input.as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
            .trim()
            .to_string())
    }
}

fn rev_parse(bare: &Path, rev: &str) -> Option<String> {
    git(bare, 0, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")], None).ok()
}

/// Commits in `base..head`, oldest first.
fn commits_between(bare: &Path, base: &str, head: &str) -> Vec<String> {
    git(bare, 0, &["rev-list", "--reverse", "--topo-order", &format!("{base}..{head}")], None)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// A three-way tree merge; `None` on conflict.
fn merge_trees(bare: &Path, merge_base: Option<&str>, ours: &str, theirs: &str) -> Option<String> {
    let mut args = vec!["merge-tree", "--write-tree", "--no-messages"];
    let mb;
    if let Some(b) = merge_base {
        mb = format!("--merge-base={b}");
        args.push(&mb);
    }
    args.extend([ours, theirs]);
    git(bare, 0, &args, None).ok().map(|out| out.lines().next().unwrap_or_default().to_string())
}

fn commit_tree(
    bare: &Path,
    clock: i64,
    tree: &str,
    parents: &[&str],
    message: &str,
    author: Option<(&str, &str, &str)>,
) -> String {
    let mut args = vec!["commit-tree", tree];
    for p in parents {
        args.extend(["-p", p]);
    }
    let bot_date = format!("{clock} +0000");
    let (name, email, date) = author.unwrap_or((BOT_NAME, BOT_EMAIL, &bot_date));
    let env = [("GIT_AUTHOR_NAME", name), ("GIT_AUTHOR_EMAIL", email), ("GIT_AUTHOR_DATE", date)];
    git_env(bare, clock, &args, Some(message), &env).expect("git commit-tree")
}

fn update_ref(bare: &Path, branch: &str, new: &str, old: Option<&str>) -> ApiResult<()> {
    let full = format!("refs/heads/{branch}");
    let mut args = vec!["update-ref", full.as_str(), new];
    if let Some(o) = old {
        args.push(o);
    }
    git(bare, 0, &args, None).map(|_| ()).map_err(|e| err(409, format!("reference update failed: {e}")))
}

fn author_of(bare: &Path, commit: &str) -> (String, String, String, String) {
    let fmt = git(bare, 0, &["show", "-s", "--format=%an%x00%ae%x00%ad%x00%B", "--date=raw", commit], None)
        .unwrap_or_default();
    let mut parts = fmt.splitn(4, '\0');
    let name = parts.next().unwrap_or_default().to_string();
    let email = parts.next().unwrap_or_default().to_string();
    let date = parts.next().unwrap_or_default().to_string();
    let message = parts.next().unwrap_or_default().to_string();
    (name, email, date, message)
}

/// Replays `commits` onto `onto` the way GitHub's rebase merge does: same authors and messages, GitHub as committer.
fn replay(bare: &Path, clock: i64, commits: &[String], onto: &str) -> Option<String> {
    let mut tip = onto.to_string();
    for c in commits {
        let parent = format!("{c}^");
        let tree = merge_trees(bare, Some(&parent), &tip, c)?;
        let (name, email, date, message) = author_of(bare, c);
        tip = commit_tree(bare, clock, &tree, &[&tip], &message, Some((&name, &email, &date)));
    }
    Some(tip)
}

// ---- API operations ----

fn repo_mut<'a>(state: &'a mut State, repo: &str) -> ApiResult<&'a mut RepoState> {
    state.repo(repo).ok_or_else(|| err(404, "Not Found"))
}

fn create_pr(
    state: &mut State,
    repo: &str,
    title: &str,
    body: &str,
    head: &str,
    base: &str,
    draft: bool,
) -> ApiResult<PullRequest> {
    let r = repo_mut(state, repo)?;
    if rev_parse(&r.bare, &format!("refs/heads/{head}")).is_none() {
        return Err(err(422, format!("head branch {head} does not exist")));
    }
    if rev_parse(&r.bare, &format!("refs/heads/{base}")).is_none() {
        return Err(err(422, format!("base branch {base} does not exist")));
    }
    if r.prs.iter().any(|p| p.open && p.head == head && p.base == base) {
        return Err(err(422, format!("A pull request already exists for {head}.")));
    }
    let pr = PullRequest {
        number: r.prs.len() as u64 + 1,
        title: title.to_string(),
        body: body.to_string(),
        head: head.to_string(),
        base: base.to_string(),
        draft,
        open: true,
        merged: false,
        merge_commit_sha: None,
        merge_method: None,
    };
    r.prs.push(pr.clone());
    Ok(pr)
}

fn pr_mut(r: &mut RepoState, number: u64) -> ApiResult<&mut PullRequest> {
    r.prs.iter_mut().find(|p| p.number == number).ok_or_else(|| err(404, "Not Found"))
}

fn retarget(state: &mut State, repo: &str, number: u64, base: &str) -> ApiResult<PullRequest> {
    let r = repo_mut(state, repo)?;
    if rev_parse(&r.bare, &format!("refs/heads/{base}")).is_none() {
        return Err(err(422, format!("base branch {base} does not exist")));
    }
    let pr = pr_mut(r, number)?;
    if !pr.open {
        return Err(err(422, "cannot change the base of a closed pull request"));
    }
    pr.base = base.to_string();
    Ok(pr.clone())
}

fn mergeable(r: &RepoState, pr: &PullRequest) -> Option<bool> {
    let base = rev_parse(&r.bare, &format!("refs/heads/{}", pr.base))?;
    let head = rev_parse(&r.bare, &format!("refs/heads/{}", pr.head))?;
    Some(merge_trees(&r.bare, None, &base, &head).is_some())
}

fn merge(
    state: &mut State,
    repo: &str,
    number: u64,
    method: MergeMethod,
    expected_head: Option<&str>,
) -> ApiResult<String> {
    state.clock += 60;
    let clock = state.clock;
    let r = repo_mut(state, repo)?;
    let pr = r.prs.iter().find(|p| p.number == number).cloned().ok_or_else(|| err(404, "Not Found"))?;
    if !pr.open {
        return Err(err(405, "Pull Request is not mergeable"));
    }
    let base_sha =
        rev_parse(&r.bare, &format!("refs/heads/{}", pr.base)).ok_or_else(|| err(422, "base branch missing"))?;
    let head_sha =
        rev_parse(&r.bare, &format!("refs/heads/{}", pr.head)).ok_or_else(|| err(422, "head branch missing"))?;
    if expected_head.is_some_and(|e| e != head_sha) {
        return Err(err(409, "Head branch was modified. Review and try the merge again."));
    }
    let merged = match method {
        MergeMethod::Merge => {
            let tree = merge_trees(&r.bare, None, &base_sha, &head_sha)
                .ok_or_else(|| err(405, "Pull Request is not mergeable"))?;
            let message = format!("Merge pull request #{number} from {}\n\n{}", pr.head, pr.title);
            commit_tree(&r.bare, clock, &tree, &[&base_sha, &head_sha], &message, None)
        }
        MergeMethod::Squash => {
            let tree = merge_trees(&r.bare, None, &base_sha, &head_sha)
                .ok_or_else(|| err(405, "Pull Request is not mergeable"))?;
            let bullets: Vec<String> = commits_between(&r.bare, &base_sha, &head_sha)
                .iter()
                .map(|c| format!("* {}", author_of(&r.bare, c).3.lines().next().unwrap_or_default()))
                .collect();
            let message = format!("{} (#{number})\n\n{}", pr.title, bullets.join("\n\n"));
            let (name, email, date, _) = author_of(&r.bare, &head_sha);
            commit_tree(&r.bare, clock, &tree, &[&base_sha], &message, Some((&name, &email, &date)))
        }
        MergeMethod::Rebase => {
            let merge_base = git(&r.bare, 0, &["merge-base", &base_sha, &head_sha], None).map_err(|e| err(405, e))?;
            let commits = commits_between(&r.bare, &merge_base, &head_sha);
            replay(&r.bare, clock, &commits, &base_sha).ok_or_else(|| err(405, "Pull Request is not mergeable"))?
        }
    };
    update_ref(&r.bare, &pr.base, &merged, Some(&base_sha))?;
    // GitHub keeps every landed head reachable (refs/pull/N/head); a native stack is rebased from it.
    git(&r.bare, 0, &["update-ref", &format!("refs/pull/{number}/head"), &head_sha], None).map_err(|e| err(500, e))?;
    {
        let p = pr_mut(r, number)?;
        p.open = false;
        p.merged = true;
        p.merge_commit_sha = Some(merged.clone());
        p.merge_method = Some(method);
    }
    if r.delete_branch_on_merge {
        delete_branch_in(r, &pr.head)?;
    }
    restack_native_stacks(r, clock, number, &merged)?;
    Ok(merged)
}

/// GitHub's native stacks: after a pull request in a stack lands, the pull requests above it are rebased onto the
/// new base and retargeted, and their branches are force-updated.
fn restack_native_stacks(r: &mut RepoState, clock: i64, landed: u64, landed_sha: &str) -> ApiResult<()> {
    let Some(stack) = r.stacks.iter().find(|s| s.contains(&landed)).cloned() else { return Ok(()) };
    let pos = stack.iter().position(|n| *n == landed).expect("in stack");
    let landed_pr = r.prs.iter().find(|p| p.number == landed).cloned().expect("landed");
    let mut onto = landed_sha.to_string();
    let mut old_base_tip =
        rev_parse(&r.bare, &format!("refs/pull/{landed}/head")).ok_or_else(|| err(500, "landed head missing"))?;
    let mut new_base = landed_pr.base.clone();
    for number in &stack[pos + 1..] {
        let pr = r.prs.iter().find(|p| p.number == *number).cloned().expect("stacked");
        if !pr.open {
            continue;
        }
        let head_sha =
            rev_parse(&r.bare, &format!("refs/heads/{}", pr.head)).ok_or_else(|| err(422, "head branch missing"))?;
        let commits = commits_between(&r.bare, &old_base_tip, &head_sha);
        let new_head = replay(&r.bare, clock, &commits, &onto).ok_or_else(|| err(409, "stack rebase conflict"))?;
        update_ref(&r.bare, &pr.head, &new_head, Some(&head_sha))?;
        let p = pr_mut(r, *number)?;
        p.base = new_base.clone();
        old_base_tip = head_sha;
        onto = new_head;
        new_base = pr.head.clone();
    }
    Ok(())
}

fn update_branch(state: &mut State, repo: &str, number: u64) -> ApiResult<String> {
    state.clock += 60;
    let clock = state.clock;
    let r = repo_mut(state, repo)?;
    let pr = r.prs.iter().find(|p| p.number == number).cloned().ok_or_else(|| err(404, "Not Found"))?;
    let base_sha =
        rev_parse(&r.bare, &format!("refs/heads/{}", pr.base)).ok_or_else(|| err(422, "base branch missing"))?;
    let head_sha =
        rev_parse(&r.bare, &format!("refs/heads/{}", pr.head)).ok_or_else(|| err(422, "head branch missing"))?;
    let tree = merge_trees(&r.bare, None, &head_sha, &base_sha).ok_or_else(|| err(422, "merge conflict"))?;
    let message = format!("Merge branch '{}' into {}", pr.base, pr.head);
    let merged = commit_tree(&r.bare, clock, &tree, &[&head_sha, &base_sha], &message, None);
    update_ref(&r.bare, &pr.head, &merged, Some(&head_sha))?;
    Ok(merged)
}

fn delete_branch(state: &mut State, repo: &str, branch: &str) -> ApiResult<()> {
    let r = repo_mut(state, repo)?;
    delete_branch_in(r, branch)
}

fn delete_branch_in(r: &mut RepoState, branch: &str) -> ApiResult<()> {
    if rev_parse(&r.bare, &format!("refs/heads/{branch}")).is_none() {
        return Err(err(422, "Reference does not exist"));
    }
    git(&r.bare, 0, &["update-ref", "-d", &format!("refs/heads/{branch}")], None).map_err(|e| err(500, e))?;
    let merged_into = r.prs.iter().find(|p| p.merged && p.head == branch).map(|p| p.base.clone());
    for p in r.prs.iter_mut().filter(|p| p.open && p.base == branch) {
        match &merged_into {
            // GitHub retargets pull requests whose base branch was merged and then deleted.
            Some(base) => p.base = base.clone(),
            // A base deleted without merging closes the pull requests on it.
            None => p.open = false,
        }
    }
    Ok(())
}

// ---- HTTP ----

fn pr_json(s: &State, repo: &str, p: &PullRequest) -> Value {
    let r = &s.repos[repo];
    json!({
        "number": p.number,
        "html_url": format!("{}/{repo}/pull/{}", s.origin, p.number),
        "title": p.title,
        "body": p.body,
        "draft": p.draft,
        "state": if p.open { "open" } else { "closed" },
        "merged": p.merged,
        "merge_commit_sha": p.merge_commit_sha,
        "mergeable": if p.open { mergeable(r, p).map_or(Value::Null, Value::Bool) } else { Value::Null },
        "head": { "ref": p.head, "sha": rev_parse(&r.bare, &format!("refs/heads/{}", p.head)) },
        "base": { "ref": p.base, "sha": rev_parse(&r.bare, &format!("refs/heads/{}", p.base)) },
    })
}

/// A query value as sent, its `%XX` escapes and `+` decoded.
fn query_decoded(value: &str) -> String {
    let (bytes, mut out, mut at) = (value.as_bytes(), vec![], 0);
    while at < bytes.len() {
        let escaped =
            bytes.get(at + 1..at + 3).and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match (bytes[at], escaped) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
                continue;
            }
            (b'+', _) => out.push(b' '),
            (byte, _) => out.push(byte),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn route(s: &mut State, method: &str, path: &str, query: &str, body: &Value) -> ApiResult<(u16, Value)> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let [repos, owner, name, rest @ ..] = parts.as_slice() else { return Err(err(404, "Not Found")) };
    if *repos != "repos" {
        return Err(err(404, "Not Found"));
    }
    let repo = format!("{owner}/{name}");
    repo_mut(s, &repo)?;
    let field = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    let number = |n: &str| n.parse::<u64>().map_err(|_| err(404, "Not Found"));
    match (method, rest) {
        ("POST", ["pulls"]) => {
            let pr = create_pr(
                s,
                &repo,
                &field("title"),
                &field("body"),
                &field("head"),
                &field("base"),
                body.get("draft").and_then(Value::as_bool).unwrap_or(false),
            )?;
            Ok((201, pr_json(s, &repo, &pr)))
        }
        ("GET", ["pulls"]) => {
            let params: BTreeMap<&str, String> =
                query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k, query_decoded(v))).collect();
            let want_state = params.get("state").map_or("open", String::as_str);
            let list: Vec<Value> = s.repos[&repo]
                .prs
                .iter()
                .filter(|p| match want_state {
                    "all" => true,
                    "closed" => !p.open,
                    _ => p.open,
                })
                .filter(|p| params.get("head").is_none_or(|h| h.split_once(':').map(|(_, b)| b) == Some(&p.head)))
                .filter(|p| params.get("base").is_none_or(|b| *b == p.base))
                .map(|p| pr_json(s, &repo, p))
                .collect();
            Ok((200, Value::Array(list)))
        }
        ("GET", ["pulls", n]) => {
            let n = number(n)?;
            let p = s.repos[&repo].prs.iter().find(|p| p.number == n).ok_or_else(|| err(404, "Not Found"))?;
            Ok((200, pr_json(s, &repo, p)))
        }
        ("PATCH", ["pulls", n]) => {
            let n = number(n)?;
            if let Some(base) = body.get("base").and_then(Value::as_str) {
                retarget(s, &repo, n, base)?;
            }
            let p = pr_mut(repo_mut(s, &repo)?, n)?;
            if let Some(t) = body.get("title").and_then(Value::as_str) {
                p.title = t.to_string();
            }
            if let Some(b) = body.get("body").and_then(Value::as_str) {
                p.body = b.to_string();
            }
            if body.get("state").and_then(Value::as_str) == Some("closed") {
                p.open = false;
            }
            let p = p.clone();
            Ok((200, pr_json(s, &repo, &p)))
        }
        ("POST", ["issues", n, "comments"]) => {
            let n = number(n)?;
            if !s.repos[&repo].prs.iter().any(|p| p.number == n) {
                return Err(err(404, "Not Found"));
            }
            let text = body.get("body").and_then(Value::as_str).ok_or_else(|| err(422, "body is missing"))?;
            let comment = Comment { id: s.next_comment, body: text.to_string() };
            s.next_comment += 1;
            repo_mut(s, &repo)?.comments.entry(n).or_default().push(comment.clone());
            Ok((201, json!({ "id": comment.id, "body": comment.body })))
        }
        ("GET", ["issues", n, "comments"]) => {
            let n = number(n)?;
            let comments = s.repos[&repo].comments.get(&n).cloned().unwrap_or_default();
            Ok((200, Value::Array(comments.iter().map(|c| json!({ "id": c.id, "body": c.body })).collect())))
        }
        ("PUT", ["pulls", n, "merge"]) => {
            let n = number(n)?;
            let method = MergeMethod::parse(body.get("merge_method").and_then(Value::as_str).unwrap_or("merge"))
                .ok_or_else(|| err(422, "unknown merge_method"))?;
            let sha = body.get("sha").and_then(Value::as_str).map(str::to_string);
            let merged = merge(s, &repo, n, method, sha.as_deref())?;
            Ok((200, json!({ "sha": merged, "merged": true, "message": "Pull Request successfully merged" })))
        }
        ("PUT", ["pulls", n, "update-branch"]) => {
            update_branch(s, &repo, number(n)?)?;
            Ok((202, json!({ "message": "Updating pull request branch." })))
        }
        ("DELETE", ["git", "refs", "heads", branch @ ..]) => {
            delete_branch(s, &repo, &branch.join("/"))?;
            Ok((204, Value::Null))
        }
        ("GET", ["branches", branch @ ..]) => {
            let name = branch.join("/");
            let sha = rev_parse(&s.repos[&repo].bare, &format!("refs/heads/{name}"))
                .ok_or_else(|| err(404, "Branch not found"))?;
            Ok((200, json!({ "name": name, "commit": { "sha": sha } })))
        }
        _ => Err(err(404, "Not Found")),
    }
}

/// The token of an `Authorization: Bearer <token>` or `token <token>` header.
fn api_token(header: &str) -> Option<&str> {
    header.strip_prefix("Bearer ").or_else(|| header.strip_prefix("token ")).map(str::trim)
}

/// Answers an API request: a JSON body, or an error as GitHub words it.
fn serve_api(state: &Mutex<State>, request: &Request, path: &str) -> (String, Vec<(String, String)>, Vec<u8>) {
    let mut s = state.lock().expect("fake GitHub state");
    let given = request.header("authorization").and_then(api_token);
    let outcome = match &s.api_token {
        Some(token) if given != Some(token.as_str()) => Err(err(401, "Bad credentials")),
        _ => {
            let body = if request.body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&request.body).unwrap_or_default()
            };
            route(&mut s, &request.method, path, &request.query, &body)
        }
    };
    let (status, out) = outcome.unwrap_or_else(|e| (e.status, json!({ "message": e.message })));
    let text = if out.is_null() { vec![] } else { out.to_string().into_bytes() };
    (format!("{status} X"), vec![("Content-Type".into(), "application/json".into())], text)
}

/// Answers a git request for `/<owner>/<name>.git/...` through `git http-backend`.
fn serve_git(
    state: &Mutex<State>,
    request: &Request,
    full_name: &str,
    rest: &str,
) -> (String, Vec<(String, String)>, Vec<u8>) {
    let (bare, password) = {
        let mut s = state.lock().expect("fake GitHub state");
        let password = s.git_password.clone();
        (s.repo(full_name).map(|r| r.bare.clone()), password)
    };
    let not_found = ("404 Not Found".to_string(), vec![], vec![]);
    let Some(bare) = bare else { return not_found };
    if let Some(password) = password
        && request.header("authorization").and_then(basic_login).is_none_or(|(_, given)| given != password)
    {
        let challenge = vec![("WWW-Authenticate".to_string(), "Basic realm=\"GitHub\"".to_string())];
        return ("401 Unauthorized".to_string(), challenge, vec![]);
    }
    let (Some(root), Some(dir)) = (bare.parent(), bare.file_name()) else { return not_found };
    let local = Request { path: format!("/{}{rest}", dir.to_string_lossy()), ..request.clone() };
    match http_backend(root, &local) {
        Ok(response) => (response.status, response.headers, response.body),
        Err(e) => ("500 Internal Server Error".to_string(), vec![], e.to_string().into_bytes()),
    }
}

/// Splits `/<owner>/<name>.git/<rest>` into `owner/name` and `/<rest>`.
fn git_path(path: &str) -> Option<(String, &str)> {
    let (owner, rest) = path.strip_prefix('/')?.split_once('/')?;
    let (name, rest) = rest.split_once(".git")?;
    (!owner.is_empty() && !name.is_empty() && !name.contains('/') && (rest.is_empty() || rest.starts_with('/')))
        .then(|| (format!("{owner}/{name}"), rest))
}

fn serve(stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(IDLE))?;
    stream.set_write_timeout(Some(IDLE))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let request = read_request(&mut reader)?;
    let surface = if request.path.starts_with(&format!("{API_PREFIX}/")) { Surface::Api } else { Surface::Git };
    state.lock().expect("fake GitHub state").seen.push(Seen {
        surface,
        method: request.method.clone(),
        path: request.path.clone(),
        authorization: request.header("authorization").map(str::to_string),
    });
    let (status, headers, body) = match surface {
        Surface::Api => serve_api(state, &request, &request.path[API_PREFIX.len()..]),
        Surface::Git => match git_path(&request.path) {
            Some((full_name, rest)) => serve_git(state, &request, &full_name, rest),
            None => ("404 Not Found".to_string(), vec![], vec![]),
        },
    };
    let mut stream = stream;
    write!(stream, "HTTP/1.1 {status}\r\n")?;
    for (name, value) in headers {
        write!(stream, "{name}: {value}\r\n")?;
    }
    write!(stream, "Content-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
    stream.write_all(&body)?;
    // A staged close (RFC 9112, section 9.6): end the response, then wait for the client to close. Closing at once can
    // reset the connection, and Windows then drops the response the client has not read yet.
    stream.shutdown(std::net::Shutdown::Write)?;
    std::io::copy(&mut reader, &mut std::io::sink()).map(drop)
}
