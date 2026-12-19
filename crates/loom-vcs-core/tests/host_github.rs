//! The GitHub host against a fake GitHub and canned servers on 127.0.0.1: the person's token is found where git keeps
//! logins, sent only to the API, and never shown; every answer the host can give maps to one rule.
#![cfg(unix)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use loom_vcs_core::host::github::{ApiOrigin, GitHub, RemoteApi};
use loom_vcs_core::host::{Host, HostKind, NewPull, PrNumber, PrState, PullEdit};
use loom_vcs_core::network::Network;
use loom_vcs_core::rule::{Failure, Next, Rule};
use loom_vcs_fakehub::{FakeGitHub, Surface};
use loom_vcs_fixtures::git::Repo;

const TOKEN: &str = "api-token-5c1e9b";

/// A scratch directory holding a bare repository `o/r.git` with `main` and `work`, a repository to look up logins
/// from, and the person's home.
struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        let dir = loom_vcs_fixtures::scratch();
        let bare = Repo::init_bare(&dir.path().join("hosted/o/r.git"));
        let author = Repo::init(&dir.path().join("author"));
        author.commit(&[("a.txt", "a\n")], "first");
        author.git(&["remote", "add", "origin", &bare.path.display().to_string()]);
        author.git(&["push", "--quiet", "origin", "main"]);
        author.git(&["checkout", "--quiet", "-b", "work"]);
        author.commit(&[("b.txt", "b\n")], "work");
        author.git(&["push", "--quiet", "origin", "work"]);
        Repo::init_bare(&dir.path().join("store.git"));
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        Self { dir }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn hub(&self) -> FakeGitHub {
        let hub = FakeGitHub::start();
        hub.serve_root(&self.path("hosted"));
        hub
    }

    /// Makes the person's credential helper answer for the https origin of `host` with `password`, and log each
    /// question.
    fn keep_login(&self, host: &str, password: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let helper = self.path("helper");
        let script = format!(
            "#!/bin/sh\ninput=$(cat)\necho \"$1 $(printf '%s\\n' \"$input\" | grep -E '^(protocol|host)=' | tr '\\n' ' ')\" \
             >> '{log}'\n[ \"$1\" = get ] || exit 0\nprintf '%s\\n' \"$input\" | grep -qx 'protocol=https' || exit 0\n\
             printf '%s\\n' \"$input\" | grep -qx 'host={host}' || exit 0\nprintf 'username=someone\\npassword={password}\\n'\n",
            log = self.path("helper.log").display()
        );
        std::fs::write(&helper, script).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(self.path("home/.gitconfig"), format!("[credential]\n\thelper = {}\n", helper.display()))
            .unwrap();
    }

    fn questions(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.path("helper.log")).unwrap_or_default();
        log.lines().map(str::to_string).collect()
    }

    fn network(&self) -> Network {
        Network::with_env([
            ("PATH".to_string(), std::env::var("PATH").unwrap()),
            ("HOME".to_string(), self.path("home").display().to_string()),
            ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
        ])
    }

    fn git_dir(&self) -> PathBuf {
        self.path("store.git")
    }

    fn github(&self, remote: &str) -> Result<GitHub, Failure> {
        GitHub::for_remote(&self.network(), &self.git_dir(), remote)
    }

    /// The host of `remote` with its API served from `api` instead.
    fn github_at(&self, remote: &str, api: &str) -> Result<GitHub, Failure> {
        let remote = RemoteApi::of(remote).unwrap();
        GitHub::connect(&self.network(), &self.git_dir(), &remote, ApiOrigin::parse(api).unwrap())
    }
}

fn refused<T: std::fmt::Debug>(result: Result<T, Failure>) -> Failure {
    result.expect_err("refused")
}

#[test]
fn a_pull_request_is_opened_edited_retargeted_and_commented_with_the_token_sent_only_to_the_api() {
    let w = World::new();
    let hub = w.hub();
    hub.require_token(TOKEN);
    w.keep_login("127.0.0.1", TOKEN);
    let github = w.github(&hub.git_url("o/r")).unwrap();

    let new =
        NewPull { title: "Work".into(), body: "Why".into(), head: "work".into(), base: "main".into(), draft: true };
    let opened = github.create(&new).unwrap();
    assert_eq!((opened.title.as_str(), opened.head.as_str(), opened.base.as_str()), ("Work", "work", "main"));
    assert!(opened.draft && opened.state == PrState::Open);
    assert_eq!(opened.url, format!("{}/o/r/pull/{}", hub.origin(), opened.number.0));
    assert_eq!(github.pull(opened.number).unwrap(), opened);
    assert_eq!(github.pulls_from("work").unwrap(), vec![opened.clone()]);
    assert!(github.pulls_from("other").unwrap().is_empty());

    let edit = PullEdit { title: Some("Better".into()), body: None, draft: None };
    let edited = github.edit(opened.number, &edit).unwrap();
    assert_eq!((edited.title.as_str(), edited.body.as_str()), ("Better", "Why"));
    github.comment(opened.number, "Superseded by #9.").unwrap();
    let comments = hub.comments("o/r", opened.number.0);
    assert_eq!(comments.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(), ["Superseded by #9."]);
    assert_eq!(github.pull(opened.number).unwrap().state, PrState::Open, "a comment never closes");

    let seen = hub.seen();
    assert!(seen.iter().all(|s| s.surface == Surface::Api), "{seen:?}");
    let bearer = format!("Bearer {TOKEN}");
    assert!(seen.iter().all(|s| s.authorization.as_deref() == Some(bearer.as_str())), "{seen:?}");
    assert!(w.questions().iter().all(|q| q == "get protocol=https host=127.0.0.1 "), "{:?}", w.questions());
}

#[test]
fn a_remote_over_ssh_without_a_login_asks_for_the_host_s_login_setup() {
    let w = World::new();
    w.keep_login("example.invalid", TOKEN);
    for remote in ["git@github.com:o/r.git", "ssh://git@ssh.github.com:443/o/r.git", "git@ghe.example.com:o/r.git"] {
        let failure = refused(w.github(remote));
        assert_eq!(failure.rule, Rule::ApiLogin, "{remote}");
        assert_eq!(failure.next, vec![Next::HostLogin(HostKind::GitHub)], "{remote}");
        assert_eq!(failure.next[0].argv(), ["gh", "auth", "setup-git"]);
    }
    let asked = w.questions();
    for host in ["github.com", "ghe.example.com"] {
        let question = format!("get protocol=https host={host} ");
        assert!(asked.contains(&question), "{asked:?}");
    }
}

#[test]
fn a_login_the_host_refuses_is_api_login_and_is_never_shown() {
    let w = World::new();
    let hub = w.hub();
    hub.require_token("another-token");
    w.keep_login("127.0.0.1", TOKEN);
    let failure = refused(w.github(&hub.git_url("o/r")).unwrap().pull(PrNumber(1)));
    assert_eq!(failure.rule, Rule::ApiLogin);
    assert!(!format!("{failure:?}").contains(TOKEN), "{failure:?}");
    assert!(!format!("{:?}", w.github(&hub.git_url("o/r")).unwrap()).contains(TOKEN));
}

/// A server on 127.0.0.1 that answers every request with `response` and keeps each request's first line.
struct Canned {
    url: String,
    lines: Arc<Mutex<Vec<String>>>,
}

impl Canned {
    fn start(response: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let lines = Arc::new(Mutex::new(vec![]));
        let kept = lines.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let idle = Some(std::time::Duration::from_secs(10));
                stream.set_read_timeout(idle).unwrap();
                stream.set_write_timeout(idle).unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() {
                    continue;
                }
                let mut header = String::new();
                while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                    header.clear();
                }
                kept.lock().unwrap().push(first.trim().to_string());
                let _closed = stream.write_all(response.as_bytes());
            }
        });
        Self { url, lines }
    }

    fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
}

/// An HTTP response with `body`.
fn response(status: &str, headers: &str, body: &str) -> String {
    format!("HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\n\r\n{body}", body.len())
}

#[test]
fn each_answer_of_the_host_maps_to_one_rule_and_a_redirect_is_never_followed() {
    let w = World::new();
    w.keep_login("127.0.0.1", TOKEN);
    let elsewhere = Canned::start(response("200 OK", "", "{}"));
    let redirect = response("301 Moved", &format!("Location: {}/x\r\n", elsewhere.url), "");
    let limited = "Retry-After: 30\r\nX-RateLimit-Remaining: 0\r\n";
    for (answer, rule, retry_after) in [
        (redirect, Rule::ProtectedRemote, None),
        (response("503 Unavailable", "", ""), Rule::Network, None),
        (response("403 Forbidden", limited, r#"{"message":"API rate limit hit."}"#), Rule::Network, Some(30)),
        (response("403 Forbidden", "", r#"{"message":"Not for you."}"#), Rule::ProtectedRemote, None),
        (response("404 Not Found", "", ""), Rule::ProtectedRemote, None),
    ] {
        let server = Canned::start(answer.clone());
        let github = w.github_at("http://127.0.0.1:1/o/r.git", &server.url).unwrap();
        let failure = refused(github.pull(PrNumber(7)));
        assert_eq!((failure.rule, failure.retry_after.map(|d| d.as_secs())), (rule, retry_after), "{answer}");
        assert_eq!(server.lines(), ["GET /repos/o/r/pulls/7 HTTP/1.1"]);
    }
    assert!(elsewhere.lines().is_empty(), "the redirect was followed");
}
