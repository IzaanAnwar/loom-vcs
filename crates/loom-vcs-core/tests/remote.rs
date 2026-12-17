//! Fetch and push against local bare remotes: tracking refs on the bridge, leases from the bridge, protected branches
//! refused before any network call, old heads kept, and nothing deleted.

mod common;

use common::{Env, prov};
use loom_vcs_core::engine::{BackendKind, Rev};
use loom_vcs_fixtures::git::Repo;

struct Setup {
    env: Env,
    remote: Repo,
    teammate: Repo,
}

fn setup() -> Setup {
    let env = Env::new(BackendKind::Git);
    let remote = Repo::init_bare(&env.dir.path().join("remote.git"));
    let teammate = Repo::init(&env.dir.path().join("teammate"));
    teammate.commit(&[("a.txt", "a\n")], "first");
    teammate.git(&["remote", "add", "origin", &remote.path.display().to_string()]);
    teammate.git(&["push", "--quiet", "origin", "main"]);
    Setup { env, remote, teammate }
}

fn url(repo: &Repo) -> String {
    repo.path.display().to_string()
}

fn remote_head(remote: &Repo, branch: &str) -> Option<String> {
    let out =
        remote.command().args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).output().unwrap();
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn bridge(s: &Setup) -> Repo {
    Repo::open(&s.env.store.git_dir(), &s.teammate)
}

#[test]
fn fetch_brings_every_branch_and_keeps_tracking_refs_of_branches_deleted_on_the_remote() {
    let s = setup();
    let p = prov("a");
    s.teammate.git(&["checkout", "--quiet", "-b", "feature"]);
    let feature = s.teammate.commit(&[("f.txt", "f\n")], "feature");
    s.teammate.git(&["push", "--quiet", "origin", "feature"]);
    let report = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let mut branches: Vec<&str> = report.updated.iter().map(|(b, _)| b.as_str()).collect();
    branches.sort();
    assert_eq!(branches, vec!["feature", "main"]);
    assert!(report.refused.is_empty());
    assert_eq!(s.env.store.read_file(&Rev::Commit(&feature), "f.txt").unwrap().unwrap(), b"f\n");

    // Nothing moved: nothing to report, no new operation.
    let ops = s.env.store.oplog(100).unwrap().len();
    assert!(s.env.store.fetch("origin", &url(&s.remote), &p).unwrap().updated.is_empty());
    assert_eq!(s.env.store.oplog(100).unwrap().len(), ops);

    // The branch moves, then is deleted on the remote: the move arrives, the deletion removes nothing here.
    let moved = s.teammate.commit(&[("f.txt", "f2\n")], "feature moves");
    s.teammate.git(&["push", "--quiet", "origin", "feature"]);
    let report = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert_eq!(report.updated, vec![("feature".to_string(), moved.clone())]);
    s.teammate.git(&["push", "--quiet", "origin", "--delete", "feature"]);
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert_eq!(bridge(&s).out(&["rev-parse", "refs/remotes/origin/feature"]), moved);
}

#[test]
fn push_creates_a_branch_then_replaces_it_under_a_lease_and_keeps_the_old_head() {
    let s = setup();
    let p = prov("a");
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let main = bridge(&s).out(&["rev-parse", "refs/remotes/origin/main"]);
    let first = s.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"1\n"))], "work", &p).unwrap();
    let pushed = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&first.commit_id), &[], &p).unwrap();
    assert_eq!(pushed.replaced, None);
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(first.commit_id.as_str()));

    // The change is rewritten; the push replaces the branch only because the bridge's lease still matches.
    let second = s.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"2\n"))], "work v2", &p).unwrap();
    let pushed = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&second.commit_id), &[], &p).unwrap();
    assert_eq!(pushed.replaced.as_deref(), Some(first.commit_id.as_str()));
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(second.commit_id.as_str()));
    assert_eq!(bridge(&s).out(&["rev-parse", "refs/loom/keep/work/1"]), first.commit_id, "the old head is kept");
    // Pushing what is already there changes nothing.
    let again = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&second.commit_id), &[], &p).unwrap();
    assert_eq!(again.replaced, None);
}

#[test]
fn a_push_over_a_teammates_newer_push_is_refused_and_the_remote_keeps_their_work() {
    let s = setup();
    let p = prov("a");
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let main = bridge(&s).out(&["rev-parse", "refs/remotes/origin/main"]);
    let mine = s.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"1\n"))], "work", &p).unwrap();
    s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&mine.commit_id), &[], &p).unwrap();

    s.teammate.git(&["fetch", "--quiet", "origin"]);
    s.teammate.git(&["checkout", "--quiet", "-b", "work", "origin/work"]);
    let theirs = s.teammate.commit(&[("t.txt", "theirs\n")], "teammate adds to work");
    s.teammate.git(&["push", "--quiet", "origin", "work"]);

    let rewrite = s.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"2\n"))], "work v2", &p).unwrap();
    let err = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&rewrite.commit_id), &[], &p);
    let message = err.expect_err("the lease is stale").to_string();
    assert!(message.contains("moved on origin"), "{message}");
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()), "their push survives");
}

#[test]
fn protected_branches_and_conflicted_changes_are_refused_before_any_network_call() {
    let s = setup();
    let p = prov("a");
    let root = s.env.store.root_commit_id();
    let c = s.env.store.write_change(&Rev::Commit(&root), &[("x", Some(b"x"))], "x", &p).unwrap();
    // A remote that does not exist: any attempt to reach it would fail with git's own error instead.
    let nowhere = s.env.dir.path().join("no-such-remote.git").display().to_string();
    for branch in ["main", "desktop-app", "release", "guarded"] {
        let err = s.env.store.push("origin", &nowhere, branch, &Rev::Commit(&c.commit_id), &["guarded"], &p);
        assert!(err.expect_err(branch).to_string().contains("protected"), "{branch}");
    }
    let err = s.env.store.push("origin", &nowhere, "x", &Rev::Commit(&root), &[], &p);
    assert!(err.expect_err("root").to_string().contains("root commit"));
    for bad in ["", "-x", "a..b", "x.lock", "a b"] {
        assert!(s.env.store.push("origin", &nowhere, bad, &Rev::Commit(&c.commit_id), &[], &p).is_err(), "{bad:?}");
    }

    let base = s.env.store.write_change(&Rev::Commit(&root), &[("f", Some(b"base\n"))], "base", &p).unwrap();
    let left = s.env.store.write_change(&Rev::Commit(&base.commit_id), &[("f", Some(b"left\n"))], "l", &p).unwrap();
    let right = s.env.store.write_change(&Rev::Commit(&base.commit_id), &[("f", Some(b"right\n"))], "r", &p).unwrap();
    s.env.store.rebase(&Rev::Change(&right.change_id), &Rev::Commit(&left.commit_id), &p).unwrap();
    let err = s.env.store.push("origin", &nowhere, "conflicted", &Rev::Change(&right.change_id), &[], &p);
    assert!(err.expect_err("conflicted").to_string().contains("conflicted"));
}

#[test]
fn a_fetched_branch_the_engine_cannot_read_is_refused_and_kept() {
    let s = setup();
    let p = prov("a");
    let blob = s.teammate.out(&["rev-parse", "HEAD:a.txt"]);
    let mut raw = b"100644 a.txt\0".to_vec();
    raw.extend((0..20).map(|i| u8::from_str_radix(&blob[i * 2..i * 2 + 2], 16).unwrap()));
    raw.extend_from_slice(b"100644 a.txt\0");
    raw.extend((0..20).map(|i| u8::from_str_radix(&blob[i * 2..i * 2 + 2], 16).unwrap()));
    let tree = s.teammate.git_stdin(&["hash-object", "-t", "tree", "-w", "--literally", "--stdin"], &raw);
    let commit = s.teammate.out(&["commit-tree", &tree, "-p", "HEAD", "-m", "twice"]);
    s.teammate.git(&["push", "--quiet", "origin", &format!("{commit}:refs/heads/odd")]);
    let report = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert_eq!(report.updated.iter().map(|(b, _)| b.as_str()).collect::<Vec<_>>(), vec!["main"]);
    assert_eq!(report.refused.len(), 1);
    assert!(report.refused[0].1.contains("twice"), "{:?}", report.refused);
    assert_eq!(bridge(&s).out(&["rev-parse", "refs/loom/refused/remotes/origin/odd"]), commit);
    assert!(s.env.store.fsck(loom_vcs_core::engine::FsckDepth::Full).unwrap().problems.is_empty());
}
