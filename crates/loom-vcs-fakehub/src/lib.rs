//! A fake GitHub for automated tests: pull requests over local bare repositories, with GitHub's landing behaviour.
//!
//! It serves the REST calls loom-vcs makes (create, read, list, update and retarget pull requests; merge them as a
//! merge commit, a squash or a rebase; "Update branch"; delete a branch) on 127.0.0.1, and does to the bare
//! repository what GitHub would do: the same merge, squash and rebase commits, auto-deleting merged branches when the
//! repository says so, retargeting pull requests whose base was merged and deleted, closing pull requests whose base
//! was deleted unmerged, and rebasing a native stack after part of it lands.
//!
//! Every git command runs with system and global configuration ignored and a fixed clock, so results are the same on
//! every machine. Nothing here ever talks to the network beyond loopback.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const BOT_NAME: &str = "GitHub";
const BOT_EMAIL: &str = "noreply@github.com";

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

struct RepoState {
    bare: PathBuf,
    prs: Vec<PullRequest>,
    delete_branch_on_merge: bool,
    /// Native stacks: pull request numbers, bottom first.
    stacks: Vec<Vec<u64>>,
}

struct State {
    repos: BTreeMap<String, RepoState>,
    /// Seconds since the epoch for the next commit GitHub writes.
    clock: i64,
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
        let listener = TcpListener::bind("127.0.0.1:0").expect("binding the fake GitHub");
        let addr = listener.local_addr().expect("local address");
        let state = Arc::new(Mutex::new(State { repos: BTreeMap::new(), clock: 1_700_100_000 }));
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

    /// The API base URL, to use in place of `https://api.github.com`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Registers `owner/name` backed by the bare repository at `bare`.
    pub fn add_repo(&self, full_name: &str, bare: &Path) {
        self.lock().repos.insert(
            full_name.to_string(),
            RepoState { bare: bare.to_path_buf(), prs: vec![], delete_branch_on_merge: false, stacks: vec![] },
        );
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

    /// Sends one HTTP request to the server and returns the status and JSON body (an HTTP client for tests).
    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> (u16, Value) {
        let mut stream = TcpStream::connect(self.addr).expect("connecting to the fake GitHub");
        let payload = body.map(Value::to_string).unwrap_or_default();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/vnd.github+json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            self.addr,
            payload.len()
        )
        .expect("sending the request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("reading the response");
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
    state.repos.get_mut(repo).ok_or_else(|| err(404, "Not Found"))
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

fn pr_json(r: &RepoState, p: &PullRequest) -> Value {
    json!({
        "number": p.number,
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

fn route(state: &Mutex<State>, method: &str, path: &str, body: &Value) -> ApiResult<(u16, Value)> {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let mut s = state.lock().map_err(|_| err(500, "state poisoned"))?;
    let [repos, owner, name, rest @ ..] = parts.as_slice() else { return Err(err(404, "Not Found")) };
    if *repos != "repos" {
        return Err(err(404, "Not Found"));
    }
    let repo = format!("{owner}/{name}");
    let field = |k: &str| body.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    match (method, rest) {
        ("POST", ["pulls"]) => {
            let pr = create_pr(
                &mut s,
                &repo,
                &field("title"),
                &field("body"),
                &field("head"),
                &field("base"),
                body.get("draft").and_then(Value::as_bool).unwrap_or(false),
            )?;
            let r = &s.repos[&repo];
            Ok((201, pr_json(r, &pr)))
        }
        ("GET", ["pulls"]) => {
            let r = s.repos.get(&repo).ok_or_else(|| err(404, "Not Found"))?;
            let params: BTreeMap<&str, &str> = query.split('&').filter_map(|kv| kv.split_once('=')).collect();
            let want_state = params.get("state").copied().unwrap_or("open");
            let list: Vec<Value> = r
                .prs
                .iter()
                .filter(|p| match want_state {
                    "all" => true,
                    "closed" => !p.open,
                    _ => p.open,
                })
                .filter(|p| params.get("head").is_none_or(|h| h.rsplit(':').next() == Some(p.head.as_str())))
                .filter(|p| params.get("base").is_none_or(|b| *b == p.base))
                .map(|p| pr_json(r, p))
                .collect();
            Ok((200, Value::Array(list)))
        }
        ("GET", ["pulls", n]) => {
            let n: u64 = n.parse().map_err(|_| err(404, "Not Found"))?;
            let r = s.repos.get(&repo).ok_or_else(|| err(404, "Not Found"))?;
            let p = r.prs.iter().find(|p| p.number == n).ok_or_else(|| err(404, "Not Found"))?;
            Ok((200, pr_json(r, p)))
        }
        ("PATCH", ["pulls", n]) => {
            let n: u64 = n.parse().map_err(|_| err(404, "Not Found"))?;
            if let Some(base) = body.get("base").and_then(Value::as_str) {
                retarget(&mut s, &repo, n, base)?;
            }
            let r = repo_mut(&mut s, &repo)?;
            let p = pr_mut(r, n)?;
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
            Ok((200, pr_json(&s.repos[&repo], &p)))
        }
        ("PUT", ["pulls", n, "merge"]) => {
            let n: u64 = n.parse().map_err(|_| err(404, "Not Found"))?;
            let method = MergeMethod::parse(body.get("merge_method").and_then(Value::as_str).unwrap_or("merge"))
                .ok_or_else(|| err(422, "unknown merge_method"))?;
            let sha = body.get("sha").and_then(Value::as_str).map(str::to_string);
            let merged = merge(&mut s, &repo, n, method, sha.as_deref())?;
            Ok((200, json!({ "sha": merged, "merged": true, "message": "Pull Request successfully merged" })))
        }
        ("PUT", ["pulls", n, "update-branch"]) => {
            let n: u64 = n.parse().map_err(|_| err(404, "Not Found"))?;
            update_branch(&mut s, &repo, n)?;
            Ok((202, json!({ "message": "Updating pull request branch." })))
        }
        ("DELETE", ["git", "refs", "heads", branch @ ..]) => {
            delete_branch(&mut s, &repo, &branch.join("/"))?;
            Ok((204, Value::Null))
        }
        ("GET", ["branches", branch @ ..]) => {
            let r = s.repos.get(&repo).ok_or_else(|| err(404, "Not Found"))?;
            let name = branch.join("/");
            let sha = rev_parse(&r.bare, &format!("refs/heads/{name}")).ok_or_else(|| err(404, "Branch not found"))?;
            Ok((200, json!({ "name": name, "commit": { "sha": sha } })))
        }
        _ => Err(err(404, "Not Found")),
    }
}

fn serve(stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut it = line.split_whitespace();
    let (method, path) = (it.next().unwrap_or("").to_string(), it.next().unwrap_or("/").to_string());
    let mut length = 0usize;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            length = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let json_body: Value =
        if body.is_empty() { Value::Null } else { serde_json::from_slice(&body).unwrap_or(Value::Null) };
    let (status, out) = match route(state, &method, &path, &json_body) {
        Ok(ok) => ok,
        Err(e) => (e.status, json!({ "message": e.message })),
    };
    let text = if out.is_null() { String::new() } else { out.to_string() };
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    )?;
    // A staged close (RFC 9112, section 9.6): end the response, then wait for the client to close. Closing at once can
    // reset the connection, and Windows then drops the response the client has not read yet.
    stream.shutdown(std::net::Shutdown::Write)?;
    std::io::copy(&mut reader, &mut std::io::sink()).map(drop)
}
