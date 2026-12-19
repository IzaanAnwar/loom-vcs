//! Fetch and push to git hosts on other machines, over HTTPS and SSH, with the person's own logins and keys: found
//! where they already keep them, used only for the remote's own host, never written, logged or shown, and never erased
//! after a refusal. Every host and proxy is a server on 127.0.0.1 run by the test; no test reaches a real host or the
//! person's own logins and keys.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};

use common::{opts, prov};
use loom_vcs_core::Error;
use loom_vcs_core::engine::{BackendKind, Repo as Store, Rev, StoreOptions};
use loom_vcs_core::network::Network;
use loom_vcs_fixtures::git::Repo;
use loom_vcs_fixtures::http::{GitHttpServer, RefusingProxy};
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
/// which writes what it was asked to `lookups.log`.
struct Person {
    home: PathBuf,
    bin: PathBuf,
    extra: Vec<(String, String)>,
}

impl Person {
    fn new(dir: &Path) -> Self {
        let (home, bin) = (dir.join("home"), dir.join("bin"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        Self { home, bin, extra: vec![] }
    }

    /// A credential helper that answers `get` after `delay` seconds: for each `(host, user, password)` whose host is
    /// asked about, with that login; with `None` as the host, for any host.
    fn helper_with(&self, answers: &[(Option<&str>, &str, &str)], delay: u32) {
        let mut script = format!(
            "#!/bin/sh\ninput=$(cat)\n\
             echo \"helper $1 $(printf '%s\\n' \"$input\" | grep -E '^(protocol|host)=' | tr '\\n' ' ')\" >> '{}'\n\
             sleep {delay}\n[ \"$1\" = get ] || exit 0\n",
            self.log_path().display()
        );
        for (host, user, password) in answers {
            let answer = format!("{{ printf 'username={user}\\npassword={password}\\n'; exit 0; }}");
            match host {
                Some(host) => {
                    script.push_str(&format!("printf '%s\\n' \"$input\" | grep -qx 'host={host}' && {answer}\n"))
                }
                None => script.push_str(&format!("{answer}\n")),
            }
        }
        let helper = self.executable("credential-helper", &script);
        self.use_helper(&helper.display().to_string());
    }

    /// A credential helper that answers every `get`, for any host, with `password` for the user `someone`.
    fn helper(&self, password: &str) {
        self.helper_with(&[(None, "someone", password)], 0);
    }

    /// Names `helper` in the person's git configuration as their credential helper.
    fn use_helper(&self, helper: &str) {
        std::fs::write(self.home.join(".gitconfig"), format!("[credential]\n\thelper = {helper}\n")).unwrap();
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

    /// Their environment: their home and git configuration, and no system git configuration (which on a developer's
    /// machine names the real keychain), plus whatever the test adds.
    fn network(&self) -> Network {
        let mut vars = vec![
            ("PATH".to_string(), std::env::var("PATH").unwrap()),
            ("HOME".to_string(), self.home.display().to_string()),
            ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
        ];
        vars.extend(self.extra.iter().cloned());
        Network::with_env(vars)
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
    let asked = format!("helper get protocol=http host={} ", server.host());
    let lookups = person.lookups();
    assert!(!lookups.is_empty() && lookups.iter().all(|l| *l == asked), "asked: {lookups:?}");
    assert!(files_holding(store.root(), TOKEN).is_empty(), "the login is in the store");
}

#[test]
fn a_proxy_that_asks_for_a_login_is_never_given_the_remote_s() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let proxy = RefusingProxy::start();
    let mut person = Person::new(&w.path("person"));
    person.helper_with(&[(Some(&server.host()), "someone", TOKEN)], 0);
    person.extra.push(("http_proxy".into(), proxy.url_with_user("alice")));
    let store = w.store(person.network());

    assert!(store.fetch("origin", &server.url("o/r.git"), &prov("a")).is_err());
    let given = proxy.authorizations();
    assert!(given.iter().all(|login| !login.contains(TOKEN)), "the proxy got the remote's login: {given:?}");
    assert!(server.accepted().is_empty());
}

#[test]
fn a_proxy_naming_only_a_user_gets_the_password_the_person_keeps_for_it_and_nothing_else() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let proxy = RefusingProxy::start();
    let proxy_url = proxy.url_with_user("alice");
    let proxy_host = proxy_url.rsplit_once('@').unwrap().1.to_string();
    let mut person = Person::new(&w.path("person"));
    person.helper_with(&[(Some(&server.host()), "someone", TOKEN), (Some(&proxy_host), "alice", "proxy-pass")], 0);
    person.extra.push(("http_proxy".into(), proxy_url));
    let store = w.store(person.network());

    // The proxy refuses every request; what counts is what it was given.
    assert!(store.fetch("origin", &server.url("o/r.git"), &prov("a")).is_err());
    let given = proxy.authorizations();
    assert!(!given.is_empty() && given.iter().all(|login| login == "alice:proxy-pass"), "{given:?}");
    assert!(
        person.lookups().contains(&format!("helper get protocol=http host={proxy_host} ")),
        "{:?}",
        person.lookups()
    );
}

#[test]
fn a_credential_helper_is_never_found_through_a_relative_path_entry() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let planted = w.path("planted");
    std::fs::create_dir_all(&planted).unwrap();
    let mut person = Person::new(&w.path("person"));
    let log = w.path("planted.log");
    let script = format!("#!/bin/sh\necho ran >> '{}'\nprintf 'username=x\\npassword={TOKEN}\\n'\n", log.display());
    let helper = person.executable("git-credential-planted", &script);
    std::fs::rename(&helper, planted.join("git-credential-planted")).unwrap();
    person.use_helper("planted");
    // A relative entry that leads from this test's directory to the planted helper.
    let cwd = std::env::current_dir().unwrap();
    let relative = format!(
        "{}{}",
        "../".repeat(cwd.components().count() - 1),
        planted.display().to_string().trim_start_matches('/')
    );
    assert!(Path::new(&relative).join("git-credential-planted").is_file(), "{relative}");
    person.extra.push(("PATH".into(), format!("{relative}:{}", std::env::var("PATH").unwrap())));
    let store = w.store(person.network());

    let message = refused(store.fetch("origin", &server.url("o/r.git"), &prov("a")));
    assert!(message.contains("keeps none for it"), "{message}");
    assert!(!log.exists(), "the planted helper ran");
}

#[test]
fn a_credential_helper_that_does_not_answer_in_time_is_stopped_with_what_to_do() {
    let w = world();
    let server = hosted(&w);
    server.require_password(TOKEN);
    let person = Person::new(&w.path("person"));
    person.helper_with(&[(None, "someone", TOKEN)], 30);
    let network = person.network().with_lookup_timeout(std::time::Duration::from_secs(1));
    let store = w.store(network);

    let message = match store.fetch("origin", &server.url("o/r.git"), &prov("a")) {
        Err(Error::Unavailable(message)) => message,
        other => panic!("not stopped: {other:?}"),
    };
    assert!(message.contains("did not answer within 1 s") && message.contains("keychain"), "{message}");
    assert_eq!(server.requests(), 0, "nothing was sent without the login");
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
    assert!(message.contains("Store a login with your git credential helper again"), "{message}");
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
    assert!(message.contains("asked for a login, and your git credential helper keeps none for it"), "{message}");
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

fn ssh_host(w: &World, authorized: &Path, identity: &Path, extra: &[&str]) -> Ssh {
    let server = SshServer::start(&w.path("sshd"), &authorized.with_extension("pub"));
    let known_hosts = w.path("client/known_hosts");
    std::fs::create_dir_all(w.path("client")).unwrap();
    std::fs::write(&known_hosts, server.known_hosts_line()).unwrap();
    let config = w.path("client/ssh_config");
    client_config(&config, identity, &known_hosts, extra);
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
    let ssh = ssh_host(&w, &key, &key, &[]);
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
    let ssh = ssh_host(&w, &key, &key.with_extension("pub"), &[]);
    std::fs::rename(&key, w.path("keys/moved_away")).unwrap();
    let network = Network::with_env([("SSH_AUTH_SOCK", agent.socket())]).with_ssh_config(&ssh.config);
    let store = w.store(network);

    let main = w.head("main").unwrap();
    let report = store.fetch("origin", &ssh.server.url(&w.bare.path), &prov("a")).unwrap();
    assert_eq!(report.updated, vec![("main".to_string(), main)]);
}

#[test]
fn an_unknown_host_key_is_refused_and_never_recorded_whatever_the_person_s_ssh_config_says() {
    let w = world();
    let key = key(&w, "id");
    let lenient = ["StrictHostKeyChecking accept-new", "UpdateHostKeys yes", "BatchMode no"];
    let ssh = ssh_host(&w, &key, &key, &lenient);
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
    let ssh = ssh_host(&w, &known, &unknown, &[]);
    let store = w.store(Network::isolated().with_ssh_config(&ssh.config));

    let message = refused(store.fetch("origin", &ssh.server.url(&w.bare.path), &prov("a")));
    assert!(message.contains("refused every SSH key offered") && message.contains("ssh-add"), "{message}");
}
