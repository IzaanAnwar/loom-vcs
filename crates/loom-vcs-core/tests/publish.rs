//! Publishing from a real store to a fake GitHub on 127.0.0.1: what reaches the host, which login goes where, and how
//! the store's commits read. No test reaches a real host or the person's own logins.
#![cfg(unix)]

mod common;

use std::path::PathBuf;

use common::{opts, prov};
use loom_vcs_core::engine::{BackendKind, ChangeInfo, Repo as Store, Rev, StoreOptions};
use loom_vcs_core::host::github::GitHub;
use loom_vcs_core::lanes::ids::CommitId;
use loom_vcs_core::network::Network;
use loom_vcs_core::publish::{
    Change, Contents, EnginePush, FileChange, GitContents, Options, Protected, Published, Publisher, Stack,
    from_letters, publish,
};
use loom_vcs_core::records::MemoryRecords;
use loom_vcs_core::rule::{Failure, Rule};
use loom_vcs_fakehub::{FakeGitHub, Surface};
use loom_vcs_fixtures::git::Repo;
use loom_vcs_fixtures::http::basic_login;

const API_TOKEN: &str = "api-token-31d7";
const GIT_PASSWORD: &str = "git-password-8e02";

/// A fake GitHub serving `o/r` with `main`, a teammate's clone of it, and a store that fetched it. Git and the API
/// each want their own login, and the person's credential helper keeps both.
struct World {
    dir: tempfile::TempDir,
    hub: FakeGitHub,
    teammate: Repo,
    store: Store,
    network: Network,
    url: String,
    main: String,
}

fn world() -> World {
    let dir = loom_vcs_fixtures::scratch();
    let path = |rel: &str| dir.path().join(rel);
    let bare = Repo::init_bare(&path("hosted/o/r.git"));
    let teammate = Repo::init(&path("teammate"));
    teammate.commit(&[("src/lib.rs", "lib\n"), ("README", "readme\n")], "first");
    teammate.git(&["remote", "add", "origin", &bare.path.display().to_string()]);
    teammate.git(&["push", "--quiet", "origin", "main"]);
    let hub = FakeGitHub::start();
    hub.serve_root(&path("hosted"));
    hub.require_token(API_TOKEN);
    hub.require_git_password(GIT_PASSWORD);
    let git_host = hub.origin().trim_start_matches("http://").to_string();
    let network = person(&path("person"), &[("http", &git_host, GIT_PASSWORD), ("https", "127.0.0.1", API_TOKEN)]);
    let store =
        Store::init(&path("store"), BackendKind::Git, &StoreOptions { network: network.clone(), ..opts(7) }).unwrap();
    let url = hub.git_url("o/r");
    let fetched = store.fetch("origin", &url, &prov("a")).unwrap();
    let main = fetched.updated.into_iter().find(|(branch, _)| branch == "main").unwrap().1;
    World { dir, hub, teammate, store, network, url, main }
}

/// A person whose credential helper answers each `(protocol, host)` with its password, and logs every question.
fn person(home: &std::path::Path, logins: &[(&str, &str, &str)]) -> Network {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::create_dir_all(home).unwrap();
    let mut script = format!(
        "#!/bin/sh\ninput=$(cat)\necho \"$1 $(printf '%s\\n' \"$input\" | grep -E '^(protocol|host)=' | tr '\\n' ' ')\" \
         >> '{}'\n[ \"$1\" = get ] || exit 0\n",
        home.join("questions.log").display()
    );
    for (protocol, host, password) in logins {
        script.push_str(&format!(
            "printf '%s\\n' \"$input\" | grep -qx 'protocol={protocol}' && printf '%s\\n' \"$input\" | grep -qx \
             'host={host}' && {{ printf 'username=someone\\npassword={password}\\n'; exit 0; }}\n"
        ));
    }
    let helper = home.join("helper");
    std::fs::write(&helper, script).unwrap();
    std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(home.join(".gitconfig"), format!("[credential]\n\thelper = {}\n", helper.display())).unwrap();
    Network::with_env([
        ("PATH".to_string(), std::env::var("PATH").unwrap()),
        ("HOME".to_string(), home.display().to_string()),
        ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
    ])
}

fn commit(hex: &str) -> CommitId {
    let bytes: Vec<u8> =
        (0..hex.len()).step_by(2).map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap()).collect();
    CommitId::new(&bytes).unwrap()
}

fn hex(commit: &CommitId) -> String {
    commit.as_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

impl World {
    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn change(&self, parent: &str, files: &[(&str, Option<&str>)], description: &str) -> ChangeInfo {
        let files: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(p, t)| (*p, t.map(str::as_bytes))).collect();
        self.store.write_change(&Rev::Commit(parent), &files, description, &prov("a")).unwrap()
    }

    fn stack(&self, changes: &[&ChangeInfo]) -> Stack {
        Stack {
            base_branch: "main".into(),
            base_commit: commit(&changes[0].parent_commit_ids[0]),
            changes: changes
                .iter()
                .map(|info| Change {
                    id: from_letters(&info.change_id).unwrap(),
                    commit: commit(&info.commit_id),
                    parent: commit(&info.parent_commit_ids[0]),
                    description: info.description.clone(),
                    conflicts: info.conflicted_paths.clone(),
                    description_conflicted: false,
                    markers_left: vec![],
                })
                .collect(),
        }
    }

    fn publish(&self, records: &mut MemoryRecords, stack: &Stack) -> Result<Vec<Published>, Failure> {
        let protected = Protected::new("main", &[]);
        let provenance = prov("a");
        let push = EnginePush {
            repo: &self.store,
            remote: "origin",
            url: &self.url,
            protected: &protected,
            provenance: &provenance,
        };
        let contents = GitContents::new(self.store.git_dir());
        let host = GitHub::for_remote(&self.network, &self.store.git_dir(), &self.url)?;
        let mut publisher = Publisher {
            remote: "origin",
            protected: &protected,
            contents: &contents,
            push: &push,
            host: &host,
            records,
        };
        publish(stack, &Options::default(), &mut publisher)
    }

    fn questions(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.path("person/questions.log")).unwrap_or_default();
        log.lines().map(str::to_string).collect()
    }
}

#[test]
fn a_stack_reaches_the_host_as_stacked_pull_requests_and_the_api_login_never_reaches_git() {
    let w = world();
    let first = w.change(&w.main, &[("src/a.rs", Some("a\n"))], "Add a\n\nBecause a.");
    let second = w.change(&first.commit_id, &[("src/b.rs", Some("b\n"))], "Add b");
    let published = w.publish(&mut MemoryRecords::default(), &w.stack(&[&first, &second])).unwrap();

    let pulls = w.hub.prs("o/r");
    let shape: Vec<(&str, &str, &str)> =
        pulls.iter().map(|p| (p.head.as_str(), p.base.as_str(), p.title.as_str())).collect();
    let (a, b) = (published[0].branch.as_str(), published[1].branch.as_str());
    assert_eq!(shape, [(a, "main", "Add a"), (b, a, "Add b")]);
    assert_eq!(w.hub.branch_sha("o/r", a).as_deref(), Some(first.commit_id.as_str()));
    assert_eq!(w.hub.branch_sha("o/r", b).as_deref(), Some(second.commit_id.as_str()));

    let seen = w.hub.seen();
    let (git, api): (Vec<_>, Vec<_>) = seen.iter().partition(|s| s.surface == Surface::Git);
    let carried = |request: &&loom_vcs_fakehub::Seen| request.authorization.as_deref().and_then(basic_login);
    assert!(git.iter().any(|r| carried(r).is_some_and(|(_, password)| password == GIT_PASSWORD)), "{git:?}");
    assert!(!api.is_empty());
    for request in &git {
        let login = request.authorization.as_deref().and_then(basic_login);
        assert!(login.as_ref().is_none_or(|(_, password)| password == GIT_PASSWORD), "{request:?}");
        assert!(!request.authorization.as_deref().unwrap_or_default().contains(API_TOKEN), "{request:?}");
    }
    let bearer = format!("Bearer {API_TOKEN}");
    assert!(api.iter().all(|request| request.authorization.as_deref() == Some(bearer.as_str())), "{api:?}");

    let git_host = w.hub.origin().trim_start_matches("http://").to_string();
    let allowed = [format!("get protocol=http host={git_host} "), "get protocol=https host=127.0.0.1 ".to_string()];
    let questions = w.questions();
    assert!(questions.iter().filter(|q| q.starts_with("get ")).all(|q| allowed.contains(q)), "{questions:?}");
    let holding: Vec<PathBuf> = loom_vcs_fixtures::list_files(w.store.root())
        .into_iter()
        .map(|rel| w.store.root().join(rel))
        .filter(|path| std::fs::read(path).is_ok_and(|b| b.windows(API_TOKEN.len()).any(|x| x == API_TOKEN.as_bytes())))
        .collect();
    assert!(holding.is_empty(), "the API login is in the store: {holding:?}");
}

#[test]
fn a_branch_a_teammate_pushed_to_since_is_never_replaced() {
    let w = world();
    let mut records = MemoryRecords::default();
    let first = w.change(&w.main, &[("src/a.rs", Some("a\n"))], "Add a");
    let published = w.publish(&mut records, &w.stack(&[&first])).unwrap();
    let branch = &published[0].branch;

    w.teammate.git(&["fetch", "--quiet", "origin", branch]);
    w.teammate.git(&["checkout", "--quiet", "-b", branch, "FETCH_HEAD"]);
    w.teammate.commit(&[("src/theirs.rs", "theirs\n")], "Theirs");
    w.teammate.git(&["push", "--quiet", "origin", branch]);
    let theirs = w.hub.branch_sha("o/r", branch).unwrap();

    let edited = w.change(&w.main, &[("src/a.rs", Some("a, better\n"))], "Add a");
    let edited = ChangeInfo { change_id: first.change_id.clone(), ..edited };
    let failure = w.publish(&mut records, &w.stack(&[&edited])).unwrap_err();
    assert_eq!(failure.rule, Rule::Lease, "{failure:?}");
    assert_eq!(w.hub.branch_sha("o/r", branch), Some(theirs));
}

#[test]
fn the_store_s_commits_read_as_their_own_patch_description_and_tree() {
    let w = world();
    let contents = GitContents::new(w.store.git_dir());
    let change = w.change(&w.main, &[("src/lib.rs", Some("mine\n")), ("tools/x.rs", Some("x\n"))], "Edit\n\nWhy.");
    let id = commit(&change.commit_id);

    let file = |path: &str, before: Option<&str>, after: &str| FileChange {
        path: path.into(),
        before: before.map(|text| text.as_bytes().to_vec()),
        after: Some(after.as_bytes().to_vec()),
    };
    let changed = [file("src/lib.rs", Some("lib\n"), "mine\n"), file("tools/x.rs", None, "x\n")];
    assert_eq!(contents.own_diff(&id).unwrap(), changed);
    assert_eq!(contents.description(&id).unwrap().trim_end(), "Edit\n\nWhy.");
    assert_eq!(hex(&contents.parent(&id).unwrap()), w.main);
    assert!(contents.has_dir(&id, "tools").unwrap() && contents.has_dir(&id, "").unwrap());
    assert!(!contents.has_dir(&commit(&w.main), "tools").unwrap() && !contents.has_dir(&id, "src/lib.rs").unwrap());

    let readme = w.change(&w.main, &[("README", Some("new\n"))], "Trunk");
    let moved = w.change(&readme.commit_id, &[("src/lib.rs", Some("mine\n")), ("tools/x.rs", Some("x\n"))], "Edit");
    assert!(contents.same_patch(&id, &commit(&moved.commit_id)).unwrap(), "only trunk moved");
    let edited =
        w.change(&readme.commit_id, &[("src/lib.rs", Some("mine, again\n")), ("tools/x.rs", Some("x\n"))], "Edit");
    assert!(!contents.same_patch(&id, &commit(&edited.commit_id)).unwrap());

    let theirs = w.change(&w.main, &[("src/lib.rs", Some("theirs\n"))], "Trunk");
    let resolved = w.change(&theirs.commit_id, &[("src/lib.rs", Some("mine\n")), ("tools/x.rs", Some("x\n"))], "Edit");
    assert!(!contents.same_patch(&id, &commit(&resolved.commit_id)).unwrap(), "a resolved conflict is a new patch");
}
