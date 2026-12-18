//! Fetch and push to git hosts on other machines, over HTTPS and SSH, with the person's own logins and keys: found
//! where they already keep them, used, never written, logged or shown, and never erased after a refusal. Every host is
//! a server on 127.0.0.1 run by the test; no test reaches a real host or the person's own logins and keys.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};

use common::{opts, prov};
use loom_vcs_core::Error;
use loom_vcs_core::engine::{BackendKind, Repo as Store, Rev, StoreOptions};
use loom_vcs_core::network::Network;
use loom_vcs_fixtures::git::Repo;
use loom_vcs_fixtures::http::GitHttpServer;
use loom_vcs_fixtures::ssh::{SshAgent, SshServer, client_config, keygen};

const TOKEN: &str = "tok-7f3a9c1e5b2d4f60";

/// A scratch directory with a bare repository `o/r.git` holding `main`, pushed by a teammate on plain git.
struct World {
    dir: tempfile::TempDir,
    bare: Repo,
    teammate: Repo,
}

fn world() -> World {
    let dir = loom_vcs_fixtures::scratch();
    let bare = Repo::init_bare(&dir.path().join("hosted/o/r.git"));
    let teammate = Repo::init(&dir.path().join("teammate"));
    teammate.commit(&[("a.txt", "a\n")], "first");
    teammate.git(&["remote", "add", "origin", &bare.path.display().to_string()]);
    teammate.git(&["push", "--quiet", "origin", "main"]);
    World { dir, bare, teammate }
}

impl World {
    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn store(&self, network: Network) -> Store {
        Store::init(&self.path("store"), BackendKind::Git, &StoreOptions { network, ..opts(7) }).unwrap()
    }

    fn head(&self, branch: &str) -> Option<String> {
        let name = format!("refs/heads/{branch}");
        let out = self.bare.command().args(["rev-parse", "--verify", "--quiet", &name]).output().unwrap();
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn branches(&self) -> Vec<String> {
        let out = self.bare.out(&["for-each-ref", "--format=%(refname:short)", "refs/heads/"]);
        out.lines().map(String::from).collect()
    }
}

/// Where the person keeps logins in a test: a home of its own whose git configuration may name a credential helper,
/// and a `gh` that answers as told. Both write what they were asked to `lookups.log`.
struct Person {
    home: PathBuf,
    bin: PathBuf,
}

impl Person {
    fn new(dir: &Path) -> Self {
        let (home, bin) = (dir.join("home"), dir.join("bin"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let person = Self { home, bin };
        person.gh(None);
        person
    }

    /// A credential helper that answers every `get` with `password` for the user `someone`.
    fn helper(&self, password: &str) {
        let log = self.log_path();
        let script = format!(
            "#!/bin/sh\necho \"helper $1 $(grep '^host=' | tr '\\n' ' ')\" >> '{}'\n\
             [ \"$1\" = get ] && printf 'username=someone\\npassword={password}\\n'\nexit 0\n",
            log.display()
        );
        let helper = self.executable("credential-helper", &script);
        std::fs::write(self.home.join(".gitconfig"), format!("[credential]\n\thelper = {}\n", helper.display()))
            .unwrap();
    }

    /// A `gh` that prints `token` for `gh auth token`, or reports no login.
    fn gh(&self, token: Option<&str>) {
        let answer = match token {
            Some(token) => format!("echo {token}"),
            None => "echo 'no oauth token found' >&2; exit 1".into(),
        };
        let script = format!("#!/bin/sh\necho \"gh $*\" >> '{}'\n{answer}\n", self.log_path().display());
        self.executable("gh", &script);
    }

    fn executable(&self, name: &str, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = self.bin.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn log_path(&self) -> PathBuf {
        self.bin.join("lookups.log")
    }

    fn lookups(&self) -> Vec<String> {
        std::fs::read_to_string(self.log_path()).unwrap_or_default().lines().map(String::from).collect()
    }

    /// Their environment: their home and git configuration, their `gh` before anything else on the PATH, and no
    /// system git configuration (which on a developer's machine names the real keychain).
    fn network(&self) -> Network {
        let path = format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap());
        Network::with_env([
            ("PATH", path),
            ("HOME", self.home.display().to_string()),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ])
    }
}

/// Every file under `root` whose bytes hold `needle`.
fn files_holding(root: &Path, needle: &str) -> Vec<PathBuf> {
    loom_vcs_fixtures::list_files(root)
        .into_iter()
        .map(|rel| root.join(rel))
        .filter(|path| {
            std::fs::read(path).is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
        })
        .collect()
}

fn refused(result: Result<impl std::fmt::Debug, Error>) -> String {
    match result {
        Err(Error::Refused(message)) => message,
        other => panic!("not refused: {other:?}"),
    }
}

fn hosted(w: &World) -> GitHttpServer {
    GitHttpServer::start(&w.path("hosted"))
}

#[test]
fn a_login_from_the_credential_helper_fetches_and_pushes_and_is_kept_nowhere() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let person = Person::new(&w.path("person"));
    person.helper(TOKEN);
    let store = w.store(person.network());
    let (p, url) = (prov("a"), server.url("o/r.git"));

    let fetched = store.fetch("origin", &url, &p).unwrap();
    let main = w.head("main").unwrap();
    assert_eq!(fetched.updated, vec![("main".to_string(), main.clone())]);
    let work = store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"w\n"))], "work", &p).unwrap();
    store.push("origin", &url, "work", &Rev::Commit(&work.commit_id), &[], &p).unwrap();
    assert_eq!(w.head("work").as_deref(), Some(work.commit_id.as_str()));

    let accepted = server.accepted();
    assert!(!accepted.is_empty() && accepted.iter().all(|user| user == "someone"), "{accepted:?}");
    let host = format!("host={}", server.host());
    let lookups = person.lookups();
    assert!(lookups.iter().all(|l| l.starts_with("helper get") && l.contains(&host)), "only asked: {lookups:?}");
    assert!(files_holding(store.root(), TOKEN).is_empty(), "the login is in the store");
}

#[test]
fn the_github_cli_is_asked_when_no_credential_helper_has_a_login() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let person = Person::new(&w.path("person"));
    person.gh(Some(TOKEN));
    let store = w.store(person.network());
    let p = prov("a");

    store.fetch("origin", &server.url("o/r.git"), &p).unwrap();
    let main = w.head("main").unwrap();
    store.push("origin", &server.url("o/r.git"), "topic", &Rev::Commit(&main), &[], &p).unwrap();
    assert_eq!(w.head("topic"), Some(main));
    assert!(server.accepted().iter().all(|user| user == "x-access-token"));
    assert!(
        person.lookups().contains(&format!("gh auth token --hostname {}", server.host())),
        "{:?}",
        person.lookups()
    );
}

#[test]
fn a_refused_login_says_what_to_do_and_is_never_erased_or_shown() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let person = Person::new(&w.path("person"));
    let stale = "tok-stale-0000-expired";
    person.helper(stale);
    let store = w.store(person.network());
    let p = prov("a");

    let message = refused(store.fetch("origin", &server.url("o/r.git"), &p));
    assert!(message.contains("refused the login from your git credential helper"), "{message}");
    assert!(message.contains("Store a login with your git credential helper"), "{message}");
    assert!(!message.contains(stale) && !message.contains(&server.url("o/r.git")), "{message}");
    assert!(server.refused() > 0);
    let lookups = person.lookups();
    assert!(lookups.iter().all(|l| l.starts_with("helper get")), "a refused login was erased or stored: {lookups:?}");
    assert!(files_holding(store.root(), stale).is_empty());
}

#[test]
fn no_login_anywhere_says_how_to_keep_one() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let person = Person::new(&w.path("person"));
    let store = w.store(person.network());

    let message = refused(store.fetch("origin", &server.url("o/r.git"), &prov("a")));
    assert!(message.contains("asked for a login, and none is kept for it"), "{message}");
    assert!(message.contains("SSH URL"), "{message}");
}

#[test]
fn a_redirect_is_never_followed_with_the_login() {
    let w = world();
    let (moved, elsewhere) = (hosted(&w), hosted(&w));
    moved.redirect_to(&format!("http://{}", elsewhere.host()));
    let person = Person::new(&w.path("person"));
    person.helper(TOKEN);
    let store = w.store(person.network());

    let message = refused(store.fetch("origin", &moved.url("o/r.git"), &prov("a")));
    assert!(message.contains("does not follow redirects"), "{message}");
    assert_eq!(elsewhere.requests(), 0, "the request went on to the other host");
}

#[test]
fn a_push_that_would_drop_a_teammates_work_is_refused_over_http_and_nothing_is_deleted() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let person = Person::new(&w.path("person"));
    person.helper(TOKEN);
    let store = w.store(person.network());
    let (p, url) = (prov("a"), server.url("o/r.git"));
    store.fetch("origin", &url, &p).unwrap();
    let main = w.head("main").unwrap();
    let mine = store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"1\n"))], "work", &p).unwrap();
    store.push("origin", &url, "work", &Rev::Commit(&mine.commit_id), &[], &p).unwrap();

    w.teammate.git(&["fetch", "--quiet", "origin"]);
    w.teammate.git(&["checkout", "--quiet", "-b", "work", "origin/work"]);
    let theirs = w.teammate.commit(&[("t.txt", "theirs\n")], "teammate adds to work");
    w.teammate.git(&["push", "--quiet", "origin", "work"]);
    let before = w.branches();

    let rewrite = store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"2\n"))], "work v2", &p).unwrap();
    let message = refused(store.push("origin", &url, "work", &Rev::Commit(&rewrite.commit_id), &[], &p));
    assert!(message.contains(&theirs), "{message}");
    assert_eq!(w.head("work"), Some(theirs), "their push survives");
    assert_eq!(w.branches(), before, "no branch was deleted");
}

#[test]
fn a_protected_branch_is_refused_before_any_login_is_looked_up_or_request_made() {
    let w = world();
    let server = hosted(&w);
    let person = Person::new(&w.path("person"));
    person.helper(TOKEN);
    let store = w.store(person.network());
    let root = store.root_commit_id();
    let change = store.write_change(&Rev::Commit(&root), &[("x", Some(b"x"))], "x", &prov("a")).unwrap();

    for branch in ["main", "production"] {
        let url = server.url("o/r.git");
        let message =
            refused(store.push("origin", &url, branch, &Rev::Commit(&change.commit_id), &["production"], &prov("a")));
        assert!(message.contains("protected"), "{message}");
    }
    assert_eq!(server.requests(), 0);
    assert!(person.lookups().is_empty(), "{:?}", person.lookups());
}

#[test]
fn plain_http_to_another_machine_is_refused_before_anything_is_sent() {
    let w = world();
    let person = Person::new(&w.path("person"));
    person.helper(TOKEN);
    let store = w.store(person.network());

    let message = refused(store.fetch("origin", "http://git.example.com/o/r.git", &prov("a")));
    assert!(message.contains("unencrypted"), "{message}");
    assert!(person.lookups().is_empty());
}

/// An SSH host for `w`'s repository that knows the key `authorized`, and the client's own files.
struct Ssh {
    server: SshServer,
    known_hosts: PathBuf,
    config: PathBuf,
}

fn ssh_host(w: &World, authorized: &Path, identity: &Path) -> Ssh {
    let server = SshServer::start(&w.path("sshd"), &authorized.with_extension("pub"));
    let known_hosts = w.path("client/known_hosts");
    std::fs::create_dir_all(w.path("client")).unwrap();
    std::fs::write(&known_hosts, server.known_hosts_line()).unwrap();
    let config = w.path("client/ssh_config");
    client_config(&config, identity, &known_hosts);
    Ssh { server, known_hosts, config }
}

fn key(w: &World, name: &str) -> PathBuf {
    std::fs::create_dir_all(w.path("keys")).unwrap();
    let path = w.path(&format!("keys/{name}"));
    keygen(&path);
    path
}

#[test]
fn ssh_with_a_key_file_fetches_and_pushes_against_a_known_host() {
    let w = world();
    let key = key(&w, "id");
    let ssh = ssh_host(&w, &key, &key);
    let store = w.store(Network::isolated().with_ssh_config(&ssh.config));
    let (p, url) = (prov("a"), ssh.server.url(&w.bare.path));

    store.fetch("origin", &url, &p).unwrap();
    let main = w.head("main").unwrap();
    let work = store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"w\n"))], "work", &p).unwrap();
    store.push("origin", &url, "work", &Rev::Commit(&work.commit_id), &[], &p).unwrap();
    assert_eq!(w.head("work").as_deref(), Some(work.commit_id.as_str()));
}

#[test]
fn ssh_with_a_key_held_by_the_agent() {
    let w = world();
    let key = key(&w, "agent_id");
    let agent = SshAgent::start(&w.path("agent"));
    agent.add(&key);
    // The client names only the public half: the private key must come from the agent.
    let ssh = ssh_host(&w, &key, &key.with_extension("pub"));
    std::fs::rename(&key, w.path("keys/moved_away")).unwrap();
    let network = Network::with_env([("SSH_AUTH_SOCK", agent.socket())]).with_ssh_config(&ssh.config);
    let store = w.store(network);

    let main = w.head("main").unwrap();
    let report = store.fetch("origin", &ssh.server.url(&w.bare.path), &prov("a")).unwrap();
    assert_eq!(report.updated, vec![("main".to_string(), main)]);
}

#[test]
fn an_unknown_host_key_is_refused_and_never_recorded() {
    let w = world();
    let key = key(&w, "id");
    let ssh = ssh_host(&w, &key, &key);
    std::fs::write(&ssh.known_hosts, "").unwrap();
    let store = w.store(Network::isolated().with_ssh_config(&ssh.config));

    let message = refused(store.fetch("origin", &ssh.server.url(&w.bare.path), &prov("a")));
    assert!(message.contains("not in your known_hosts") && message.contains("ssh -T"), "{message}");
    assert_eq!(std::fs::read_to_string(&ssh.known_hosts).unwrap(), "", "a host key was recorded");
}

#[test]
fn a_key_the_host_does_not_know_is_refused_with_what_to_do() {
    let w = world();
    let (known, unknown) = (key(&w, "known"), key(&w, "unknown"));
    let ssh = ssh_host(&w, &known, &unknown);
    let store = w.store(Network::isolated().with_ssh_config(&ssh.config));

    let message = refused(store.fetch("origin", &ssh.server.url(&w.bare.path), &prov("a")));
    assert!(message.contains("refused every SSH key offered") && message.contains("ssh-add"), "{message}");
}
