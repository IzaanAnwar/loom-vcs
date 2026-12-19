//! The fake GitHub's one origin: git over smart HTTP and the REST API side by side, each asking for its own
//! credential when told to, every request recorded with the credential it carried; comments on pull requests; and the
//! `fakehub` program serving a directory of bare repositories.

use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};

use loom_vcs_fakehub::{FakeGitHub, Surface};
use loom_vcs_fixtures::git::Repo;
use serde_json::json;

/// A bare repository `acme/widgets.git` under a root, with `main` pushed from a work clone over the filesystem.
fn hosted() -> (tempfile::TempDir, Repo) {
    let dir = loom_vcs_fixtures::scratch();
    let remote = Repo::init_bare(&dir.path().join("root/acme/widgets.git"));
    let work = Repo::init(&dir.path().join("seed"));
    work.commit(&[("base.txt", "base\n")], "base");
    work.git(&["push", "--quiet", &remote.path.display().to_string(), "main"]);
    (dir, work)
}

#[test]
fn git_and_the_api_share_one_origin_and_a_branch_pushed_over_git_opens_a_pull_request() {
    let (dir, seed) = hosted();
    let hub = FakeGitHub::start();
    hub.serve_root(&dir.path().join("root"));
    let clone = dir.path().join("clone");
    seed.git(&["clone", "--quiet", &hub.git_url("acme/widgets"), &clone.display().to_string()]);
    let work = Repo::open(&clone, &seed);
    work.git(&["checkout", "--quiet", "-b", "feature"]);
    let head = work.commit(&[("f.txt", "f\n")], "add f");
    work.git(&["push", "--quiet", "origin", "feature"]);
    assert_eq!(hub.branch_sha("acme/widgets", "feature"), Some(head.clone()));

    let (status, pr) = hub.request(
        "POST",
        "/repos/acme/widgets/pulls",
        Some(&json!({"title": "f", "head": "feature", "base": "main"})),
    );
    assert_eq!(status, 201);
    assert_eq!(pr["head"]["sha"], head);
    assert_eq!(pr["html_url"], format!("{}/acme/widgets/pull/1", hub.origin()));
    let (status, list) = hub.request("GET", "/repos/acme/widgets/pulls?state=all&head=acme%3Afeature", None);
    assert_eq!((status, list.as_array().map(Vec::len)), (200, Some(1)), "an escaped head filter is read");
    assert!(hub.seen().iter().any(|s| s.surface == Surface::Git && s.path.contains("git-receive-pack")));
    assert!(hub.seen().iter().any(|s| s.surface == Surface::Api && s.path == "/api/v3/repos/acme/widgets/pulls"));
}

#[test]
fn each_side_asks_for_its_own_credential_and_every_one_sent_is_recorded_where_it_arrived() {
    let (dir, seed) = hosted();
    let hub = FakeGitHub::start();
    hub.serve_root(&dir.path().join("root"));
    hub.require_token("api-token-1");
    hub.require_git_password("git-password-1");

    let refused = seed.command().args(["ls-remote", &hub.git_url("acme/widgets")]).output().unwrap();
    assert!(!refused.status.success(), "git needs its password");
    let with_password = hub.origin().replace("http://", "http://x:git-password-1@") + "/acme/widgets.git";
    seed.git(&["ls-remote", &with_password]);

    let (status, _) = hub.request("GET", "/repos/acme/widgets/pulls", None);
    assert_eq!(status, 200, "the test client carries the token");
    let git_auth: Vec<_> =
        hub.seen().into_iter().filter(|s| s.surface == Surface::Git).filter_map(|s| s.authorization).collect();
    assert!(!git_auth.is_empty() && git_auth.iter().all(|a| a.starts_with("Basic ")), "{git_auth:?}");
    let api_auth: Vec<_> =
        hub.seen().into_iter().filter(|s| s.surface == Surface::Api).filter_map(|s| s.authorization).collect();
    assert_eq!(api_auth, ["Bearer api-token-1"]);
}

#[test]
fn an_api_request_without_the_token_is_refused_as_github_does() {
    use std::io::{Read as _, Write as _};

    let (dir, _seed) = hosted();
    let hub = FakeGitHub::start();
    hub.serve_root(&dir.path().join("root"));
    hub.require_token("t");
    let mut stream = std::net::TcpStream::connect(hub.origin().trim_start_matches("http://")).unwrap();
    write!(stream, "GET /api/v3/repos/acme/widgets/pulls HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 401") && answer.contains("Bad credentials"), "{answer}");
    assert_eq!(hub.request("GET", "/repos/acme/widgets/pulls", None).0, 200);
    assert_eq!(hub.request("GET", "/repos/acme/nothing/pulls", None).0, 404);
}

#[test]
fn comments_on_a_pull_request_are_kept_in_order_and_never_close_it() {
    let (dir, seed) = hosted();
    let hub = FakeGitHub::start();
    hub.serve_root(&dir.path().join("root"));
    let bare = Repo::open(&dir.path().join("root/acme/widgets.git"), &seed);
    let main = bare.out(&["rev-parse", "main"]);
    bare.git(&["update-ref", "refs/heads/feature", &main]);
    hub.create_pr("acme/widgets", "f", "feature", "main").unwrap();
    for text in ["first", "Superseded by #2."] {
        let (status, made) =
            hub.request("POST", "/repos/acme/widgets/issues/1/comments", Some(&json!({ "body": text })));
        assert_eq!((status, made["body"].as_str()), (201, Some(text)));
    }
    let (_, listed) = hub.request("GET", "/repos/acme/widgets/issues/1/comments", None);
    let bodies: Vec<_> = listed.as_array().unwrap().iter().map(|c| c["body"].as_str().unwrap()).collect();
    assert_eq!(bodies, ["first", "Superseded by #2."]);
    assert_eq!(hub.comments("acme/widgets", 1).len(), 2);
    assert!(hub.pr("acme/widgets", 1).open);
    assert_eq!(hub.request("POST", "/repos/acme/widgets/issues/9/comments", Some(&json!({"body": "x"}))).0, 404);
}

#[test]
fn the_program_serves_a_directory_of_bare_repositories_on_loopback() {
    let (dir, seed) = hosted();
    let mut child = Command::new(env!("CARGO_BIN_EXE_fakehub"))
        .arg(dir.path().join("root"))
        .args(["--token", "tok"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut origin = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut origin).unwrap();
    let origin = origin.trim().to_string();
    let listed = seed.command().args(["ls-remote", &format!("{origin}/acme/widgets.git"), "main"]).output();
    let _ = child.kill();
    let _ = child.wait();
    assert!(origin.starts_with("http://127.0.0.1:"), "{origin}");
    let listed = listed.unwrap();
    assert!(String::from_utf8_lossy(&listed.stdout).contains("refs/heads/main"), "{listed:?}");
    let usage = Command::new(env!("CARGO_BIN_EXE_fakehub")).arg("--port").output().unwrap();
    assert_eq!(usage.status.code(), Some(2));
}
