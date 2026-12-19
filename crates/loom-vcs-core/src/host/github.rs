//! GitHub's review API, on github.com and on GitHub Enterprise Server, as a [`Host`].
//!
//! The person's token comes from their own git credential helper, asked for the host's https origin even when git
//! reaches the remote over ssh. It is sent only in the `Authorization` header of a request to that host's API origin:
//! never to git, never after a redirect, and never over plain HTTP except to this machine. No message, error or debug
//! output repeats it.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use ureq::http::{HeaderValue, Response, StatusCode};

use super::{Host, HostKind, NewPull, PrNumber, PrState, PullEdit, PullRequest};
use crate::lanes::ids::CommitId;
use crate::network::{ApiToken, Endpoint, Network, find_api_token};
use crate::rule::{Failure, Next, Rule};

/// The GitHub API version every request is written against.
const API_VERSION: &str = "2022-11-28";
/// Longest answer read from the API; a page of pull requests is far smaller.
const MAX_ANSWER: u64 = 8 * 1024 * 1024;

/// Where a host serves its review API: `https://api.github.com`, `https://<host>/api/v3` for GitHub Enterprise
/// Server, or plain HTTP on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiOrigin {
    /// Scheme, authority and path prefix, without a trailing slash.
    base: String,
    /// The `host[:port]` requests go to.
    authority: String,
    tls: bool,
}

impl ApiOrigin {
    /// Reads an API origin URL. Plain HTTP is refused unless it names this machine: the token would cross the network
    /// unencrypted.
    pub fn parse(url: &str) -> Result<Self, Failure> {
        let refuse = |why: &str| Failure::new(Rule::Usage, format!("the API origin {url:?} {why}"));
        let (scheme, rest) = url.split_once("://").ok_or_else(|| refuse("is not a URL"))?;
        let tls = match scheme {
            "https" => true,
            "http" => false,
            _ => return Err(refuse("is neither https:// nor http://")),
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let authority_ok = !authority.is_empty()
            && authority.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
            && !authority.starts_with(['-', '.', ':']);
        if !authority_ok {
            return Err(refuse("does not name a host by itself (no login, query or fragment)"));
        }
        let path_ok = path.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b)) && !path.contains("..");
        if !path_ok {
            return Err(refuse("has a path that is not a plain API prefix"));
        }
        if !tls && !is_loopback(authority) {
            return Err(refuse("uses http://, which would send the login unencrypted; only this machine may"));
        }
        let path = path.trim_end_matches('/');
        let base =
            if path.is_empty() { format!("{scheme}://{authority}") } else { format!("{scheme}://{authority}/{path}") };
        Ok(Self { base, authority: authority.to_string(), tls })
    }

    pub fn as_str(&self) -> &str {
        &self.base
    }
}

/// A repository on a host: `owner/name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoName {
    pub owner: String,
    pub name: String,
}

impl RepoName {
    pub fn new(owner: &str, name: &str) -> Result<Self, Failure> {
        let part = |s: &str| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        if part(owner) && part(name) {
            Ok(Self { owner: owner.to_string(), name: name.to_string() })
        } else {
            Err(Failure::new(Rule::Usage, format!("{owner}/{name} is not a repository name a host serves")))
        }
    }
}

/// What reaching a remote's review API takes, read from the remote's URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteApi {
    /// The host whose https origin the person's credential helper keeps the token under.
    pub web_host: String,
    pub api: ApiOrigin,
    pub repo: RepoName,
}

impl RemoteApi {
    /// The API of the host a remote URL names: github.com's own API host, or the host's `/api/v3` for GitHub
    /// Enterprise Server. A remote over ssh has its API on the same host name, over https. A remote on this machine
    /// over plain HTTP has its API there too, as test hosts do.
    pub fn of(url: &str) -> Result<Self, Failure> {
        let endpoint = Endpoint::parse(url).map_err(|why| Failure::new(Rule::Usage, format!("the remote: {why}")))?;
        let (web_host, api) = match endpoint {
            Endpoint::Http { tls: false, host, .. } => (host_name(&host).to_string(), format!("http://{host}/api/v3")),
            Endpoint::Http { tls: true, host, .. } => web_and_api(host),
            // GitHub's ssh service on port 443 has its own name.
            Endpoint::Ssh { host, .. } if host == "ssh.github.com" => web_and_api("github.com".to_string()),
            Endpoint::Ssh { host, .. } => web_and_api(host),
            Endpoint::Local(_) => {
                return Err(Failure::new(
                    Rule::Usage,
                    "the remote is a repository on this disk, which has no pull requests; publish to a git host",
                ));
            }
        };
        let (owner, name) = repo_path(url)
            .ok_or_else(|| Failure::new(Rule::Usage, "the remote's URL does not name an owner and a repository"))?;
        Ok(Self { web_host, api: ApiOrigin::parse(&api)?, repo: RepoName::new(owner, name)? })
    }
}

fn web_and_api(web_host: String) -> (String, String) {
    let api = if web_host == "github.com" {
        "https://api.github.com".to_string()
    } else {
        format!("https://{web_host}/api/v3")
    };
    (web_host, api)
}

/// The `owner/name` a remote URL's path ends in, without `.git`.
fn repo_path(url: &str) -> Option<(&str, &str)> {
    let path = match url.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => url.split_once(':')?.1,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.rsplit_once('/')?;
    Some((owner.rsplit('/').next()?, name))
}

/// A host without its port. An IPv6 address keeps its brackets.
fn host_name(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port))
            if port.bytes().all(|b| b.is_ascii_digit()) && (!name.contains(':') || name.ends_with(']')) =>
        {
            name
        }
        _ => host,
    }
}

fn is_loopback(authority: &str) -> bool {
    matches!(host_name(authority), "127.0.0.1" | "localhost" | "[::1]")
}

pub struct GitHub {
    api: ApiOrigin,
    repo: RepoName,
    token: ApiToken,
    agent: ureq::Agent,
}

impl std::fmt::Debug for GitHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitHub").field("api", &self.api).field("repo", &self.repo).finish_non_exhaustive()
    }
}

impl GitHub {
    /// The review API of the remote at `url`, logged in with the person's own token. `git_dir` is the store's git
    /// repository, whose configuration is checked before the person's credential helper runs.
    pub fn for_remote(network: &Network, git_dir: &Path, url: &str) -> Result<Self, Failure> {
        let remote = RemoteApi::of(url)?;
        Self::connect(network, git_dir, &remote, remote.api.clone())
    }

    /// [`GitHub::for_remote`] with the API served at `api` instead of where the remote's URL says.
    pub fn connect(network: &Network, git_dir: &Path, remote: &RemoteApi, api: ApiOrigin) -> Result<Self, Failure> {
        let token = find_api_token(network, git_dir, &remote.web_host)
            .map_err(|e| Failure::new(Rule::ApiLogin, format!("looking up your login for {}: {e}", remote.web_host)))?
            .ok_or_else(|| no_login(remote))?;
        let proxy = if api.tls { network.https_proxy(&api.authority) } else { None };
        let proxy = proxy
            .map(|url| ureq::Proxy::new(&url))
            .transpose()
            .map_err(|_| Failure::new(Rule::Usage, "the https proxy your environment names is not a URL"))?;
        let tls = ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .https_only(api.tls)
            .proxy(proxy)
            .user_agent("loom-vcs")
            .timeout_connect(Some(Duration::from_secs(30)))
            .timeout_global(Some(Duration::from_secs(120)))
            .tls_config(tls)
            .build();
        Ok(Self { api, repo: remote.repo.clone(), token, agent: config.into() })
    }

    /// Sends one request about the repository and returns the JSON answer of a 2xx response.
    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Failure> {
        let url = format!("{}/repos/{}/{}/{path}", self.api.base, self.repo.owner, self.repo.name);
        let mut authorization = HeaderValue::from_bytes(self.token.bearer().expose())
            .map_err(|_| Failure::new(Rule::ApiLogin, "your login for the host is not one an HTTP header can carry"))?;
        authorization.set_sensitive(true);
        let request = ureq::http::Request::builder()
            .method(method)
            .uri(&url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", API_VERSION)
            .header("Authorization", authorization);
        let built = |e: ureq::http::Error| Failure::new(Rule::Bug, format!("building a request: {e}"));
        let sent = match body {
            Some(body) => self
                .agent
                .run(request.header("Content-Type", "application/json").body(body.to_string()).map_err(built)?),
            None => self.agent.run(request.body(()).map_err(built)?),
        };
        let response = sent.map_err(|e| {
            Failure::new(Rule::Network, self.token.redact(&format!("could not reach {}: {e}", self.api.base)))
        })?;
        self.answer(&format!("{method} {path}"), response)
    }

    fn answer(&self, what: &str, mut response: Response<ureq::Body>) -> Result<Value, Failure> {
        let status = response.status();
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let (retry_after, remaining) = (header("retry-after"), header("x-ratelimit-remaining"));
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_ANSWER)
            .read_to_string()
            .map_err(|e| Failure::new(Rule::Network, format!("reading the answer to {what}: {e}")))?;
        if status.is_success() {
            if text.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&text)
                .map_err(|e| Failure::new(Rule::Bug, format!("the answer to {what} is not JSON: {e}")));
        }
        let said = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| status.canonical_reason().unwrap_or("no reason").to_string());
        let said = self.token.redact(&said);
        let rate_limited = status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN && (remaining.as_deref() == Some("0") || retry_after.is_some()));
        let failure = if status == StatusCode::UNAUTHORIZED {
            Failure::new(Rule::ApiLogin, format!("the host refused your login: {said}"))
        } else if rate_limited {
            Failure::new(Rule::Network, format!("{what}: the host limits how often it is asked: {said}"))
        } else if status.is_server_error() {
            Failure::new(Rule::Network, format!("{what}: the host failed: {said}"))
        } else if status.is_redirection() {
            Failure::new(
                Rule::ProtectedRemote,
                format!(
                    "{what}: the host answered with a redirect, which is never followed with your login; the \
                     repository may have moved"
                ),
            )
        } else {
            Failure::new(Rule::ProtectedRemote, format!("{what}: the host refused: {said}"))
        };
        let retry_after = retry_after.and_then(|s| s.parse().ok()).map(Duration::from_secs);
        Err(Failure { retry_after, ..failure })
    }
}

/// `api-login`: the person keeps no token for the host. `gh auth setup-git` makes the login `gh` holds for each of its
/// hosts, github.com or an Enterprise Server, the one git's credential helpers give.
fn no_login(remote: &RemoteApi) -> Failure {
    Failure::new(
        Rule::ApiLogin,
        format!(
            "your git credential helpers keep no login for https://{}; log in with `gh`, then let git use that login",
            remote.web_host
        ),
    )
    .with_next(Next::HostLogin(HostKind::GitHub))
}

fn pull_from(value: &Value) -> Result<PullRequest, Failure> {
    let bad = || Failure::new(Rule::Bug, "the review API answered with a pull request missing a field");
    let text = |pointer: &str| value.pointer(pointer).and_then(Value::as_str).map(str::to_string);
    let merged = value.get("merged").and_then(Value::as_bool).unwrap_or(false)
        || value.get("merged_at").is_some_and(|v| !v.is_null());
    let commit = |pointer: &str| text(pointer).as_deref().and_then(commit_from_hex).ok_or_else(bad);
    let state = match (text("/state").as_deref(), merged) {
        (_, true) => PrState::Merged { commit: commit("/merge_commit_sha")? },
        (Some("open"), false) => PrState::Open,
        (Some("closed"), false) => PrState::Closed,
        _ => return Err(bad()),
    };
    Ok(PullRequest {
        number: PrNumber(value.get("number").and_then(Value::as_u64).ok_or_else(bad)?),
        title: text("/title").unwrap_or_default(),
        body: text("/body").unwrap_or_default(),
        head: text("/head/ref").ok_or_else(bad)?,
        base: text("/base/ref").ok_or_else(bad)?,
        head_commit: commit("/head/sha")?,
        draft: value.get("draft").and_then(Value::as_bool).unwrap_or(false),
        state,
        url: text("/html_url").ok_or_else(bad)?,
    })
}

/// A commit id written as hex, as hosts and git print it.
pub(crate) fn commit_from_hex(hex: &str) -> Option<CommitId> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> =
        (0..hex.len()).step_by(2).map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok()).collect();
    CommitId::new(&bytes?).ok()
}

/// `text` safe as one query value.
fn query_value(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

impl Host for GitHub {
    fn pull(&self, number: PrNumber) -> Result<PullRequest, Failure> {
        pull_from(&self.call("GET", &format!("pulls/{}", number.0), None)?)
    }

    fn pulls_from(&self, head: &str) -> Result<Vec<PullRequest>, Failure> {
        let head = query_value(&format!("{}:{head}", self.repo.owner));
        let list = self.call("GET", &format!("pulls?state=all&head={head}&per_page=100"), None)?;
        let list = list.as_array().ok_or_else(|| Failure::new(Rule::Bug, "the review API's list is not a list"))?;
        let mut pulls = list.iter().map(pull_from).collect::<Result<Vec<_>, _>>()?;
        pulls.sort_by_key(|pull| std::cmp::Reverse(pull.number.0));
        Ok(pulls)
    }

    fn create(&self, pull: &NewPull) -> Result<PullRequest, Failure> {
        let body = json!({
            "title": pull.title, "body": pull.body, "head": pull.head, "base": pull.base, "draft": pull.draft,
        });
        pull_from(&self.call("POST", "pulls", Some(&body))?)
    }

    fn edit(&self, number: PrNumber, edit: &PullEdit) -> Result<PullRequest, Failure> {
        if edit.draft.is_some() {
            return Err(Failure::new(
                Rule::Usage,
                "GitHub's REST API cannot change whether a pull request is a draft; change it on its page",
            ));
        }
        let mut body = serde_json::Map::new();
        if let Some(title) = &edit.title {
            body.insert("title".into(), title.clone().into());
        }
        if let Some(text) = &edit.body {
            body.insert("body".into(), text.clone().into());
        }
        pull_from(&self.call("PATCH", &format!("pulls/{}", number.0), Some(&Value::Object(body)))?)
    }

    fn retarget(&self, number: PrNumber, base: &str) -> Result<PullRequest, Failure> {
        pull_from(&self.call("PATCH", &format!("pulls/{}", number.0), Some(&json!({ "base": base })))?)
    }

    fn comment(&self, number: PrNumber, body: &str) -> Result<(), Failure> {
        self.call("POST", &format!("issues/{}/comments", number.0), Some(&json!({ "body": body }))).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_reaches_only_this_machine() {
        for local in ["http://127.0.0.1:8080/api/v3", "http://localhost/api/v3", "http://[::1]:9/api/v3"] {
            assert!(ApiOrigin::parse(local).is_ok(), "{local}");
        }
        for refused in [
            "http://api.github.com",
            "http://127.0.0.1.example.com/api/v3",
            "https://user:pw@api.github.com",
            "https://api.github.com/?x=1",
            "https://api.github.com/../x",
            "ftp://api.github.com",
        ] {
            assert_eq!(ApiOrigin::parse(refused).map_err(|f| f.rule), Err(Rule::Usage), "{refused}");
        }
        let ghe = ApiOrigin::parse("https://ghe.example.com/api/v3/").unwrap();
        assert_eq!(ghe.as_str(), "https://ghe.example.com/api/v3");
    }

    #[test]
    fn a_remote_names_its_api_and_the_host_its_login_is_kept_for_whatever_the_transport() {
        let cases = [
            ("https://github.com/o/r.git", "github.com", "https://api.github.com"),
            ("git@github.com:o/r.git", "github.com", "https://api.github.com"),
            ("ssh://git@ssh.github.com:443/o/r.git", "github.com", "https://api.github.com"),
            ("https://ghe.example.com:8443/o/r", "ghe.example.com:8443", "https://ghe.example.com:8443/api/v3"),
            ("ssh://git@ghe.example.com:2222/o/r.git", "ghe.example.com", "https://ghe.example.com/api/v3"),
            ("http://127.0.0.1:4000/o/r.git", "127.0.0.1", "http://127.0.0.1:4000/api/v3"),
        ];
        for (url, web_host, api) in cases {
            let remote = RemoteApi::of(url).unwrap();
            assert_eq!((remote.web_host.as_str(), remote.api.as_str()), (web_host, api), "{url}");
            assert_eq!(remote.repo, RepoName::new("o", "r").unwrap(), "{url}");
        }
        for refused in
            ["/srv/r.git", "https://github.com/r.git", "http://github.com/o/r.git", "https://t:x@github.com/o/r"]
        {
            assert_eq!(RemoteApi::of(refused).map_err(|f| f.rule), Err(Rule::Usage), "{refused}");
        }
    }

    #[test]
    fn a_branch_with_any_byte_stays_one_query_value() {
        assert_eq!(query_value("o:topic/a&b=c d"), "o%3Atopic%2Fa%26b%3Dc%20d");
    }
}
