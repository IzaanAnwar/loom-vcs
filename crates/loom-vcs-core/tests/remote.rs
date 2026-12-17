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
    env.store.authorize_local_remote(&remote.path).unwrap();
    Setup { env, remote, teammate }
}

/// A commit whose tree names `a.txt` twice, which git stores and jj cannot read.
fn bad_commit(s: &Setup, message: &str) -> String {
    let blob = s.teammate.out(&["rev-parse", "HEAD:a.txt"]);
    let mut raw = vec![];
    for _ in 0..2 {
        raw.extend_from_slice(b"100644 a.txt\0");
        raw.extend((0..20).map(|i| u8::from_str_radix(&blob[i * 2..i * 2 + 2], 16).unwrap()));
    }
    let tree = s.teammate.git_stdin(&["hash-object", "-t", "tree", "-w", "--literally", "--stdin"], &raw);
    s.teammate.out(&["commit-tree", &tree, "-p", "HEAD", "-m", message])
}

fn push_raw(s: &Setup, commit: &str, branch: &str) {
    s.teammate.git(&["push", "--quiet", "--force", "origin", &format!("{commit}:refs/heads/{branch}")]);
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

    // A fetch brings their push in; it does not make the rewrite safe.
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let err = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&rewrite.commit_id), &[], &p);
    let message = err.expect_err("still their work on top").to_string();
    assert!(message.contains("moved on origin"), "{message}");
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()), "their push still survives");
}

#[test]
fn a_branch_loom_vcs_did_not_create_is_never_replaced() {
    let s = setup();
    let p = prov("a");
    s.teammate.git(&["checkout", "--quiet", "-b", "theirs"]);
    let theirs = s.teammate.commit(&[("t.txt", "t\n")], "their branch");
    s.teammate.git(&["push", "--quiet", "origin", "theirs"]);
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let mine = s.env.store.write_change(&Rev::Commit(&theirs), &[("m.txt", Some(b"m\n"))], "mine", &p).unwrap();
    let err = s.env.store.push("origin", &url(&s.remote), "theirs", &Rev::Commit(&mine.commit_id), &[], &p);
    let message = err.expect_err("their branch").to_string();
    assert!(message.contains("did not create"), "{message}");
    assert_eq!(remote_head(&s.remote, "theirs").as_deref(), Some(theirs.as_str()));
}

#[test]
fn pushing_the_same_commit_again_still_checks_the_remote() {
    let s = setup();
    let p = prov("a");
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let main = bridge(&s).out(&["rev-parse", "refs/remotes/origin/main"]);
    let work = s.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"1\n"))], "work", &p).unwrap();
    s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&work.commit_id), &[], &p).unwrap();
    s.teammate.git(&["push", "--quiet", "origin", "--delete", "work"]);
    let err = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&work.commit_id), &[], &p);
    assert!(err.is_err(), "the branch is gone from the remote; nothing there to report as pushed");
    assert_eq!(remote_head(&s.remote, "work"), None, "and a deleted branch is not recreated over the lease");
}

#[test]
fn a_local_remote_must_be_an_authorized_bare_repository() {
    let s = setup();
    let p = prov("a");
    let c =
        s.env.store.write_change(&Rev::Commit(&s.env.store.root_commit_id()), &[("x", Some(b"x"))], "x", &p).unwrap();
    let before = s.teammate.out(&["for-each-ref"]);
    let err = s.env.store.authorize_local_remote(&s.teammate.path).unwrap_err().to_string();
    assert!(err.contains("not a bare repository"), "{err}");
    let err = s.env.store.authorize_local_remote(&s.teammate.path.join(".git")).unwrap_err().to_string();
    assert!(err.contains("not a bare repository"), "{err}");
    for target in [url(&s.teammate), s.teammate.path.join(".git").display().to_string()] {
        let err = s.env.store.push("origin", &target, "x", &Rev::Commit(&c.commit_id), &[], &p).unwrap_err();
        assert!(err.to_string().contains("not authorized"), "{err}");
        assert!(s.env.store.fetch("other", &target, &p).unwrap_err().to_string().contains("not authorized"));
    }
    assert_eq!(s.teammate.out(&["for-each-ref"]), before, "the clone's .git is untouched");
    let other = Repo::init_bare(&s.env.dir.path().join("other.git"));
    let err = s.env.store.push("origin", &url(&other), "x", &Rev::Commit(&c.commit_id), &[], &p).unwrap_err();
    assert!(err.to_string().contains("not authorized"), "a bare remote too, until it is authorized: {err}");
    s.env.store.authorize_local_remote(&other.path).unwrap();
    s.env.store.push("origin2", &url(&other), "x", &Rev::Commit(&c.commit_id), &[], &p).unwrap();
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
    assert_eq!(bridge(&s).out(&["rev-parse", &format!("refs/loom/refused/remotes/origin/odd/{commit}")]), commit);
    assert!(s.env.store.fsck(loom_vcs_core::engine::FsckDepth::Full).unwrap().problems.is_empty());
}

#[test]
fn a_refused_tree_stays_refused_on_every_fetch_and_on_every_branch_that_shares_it() {
    let s = setup();
    let p = prov("a");
    let first = bad_commit(&s, "twice");
    push_raw(&s, &first, "odd");
    assert_eq!(s.env.store.fetch("origin", &url(&s.remote), &p).unwrap().refused.len(), 1);
    // The same branch again, unchanged.
    let again = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert_eq!(again.refused.len(), 1, "{again:?}");
    assert!(again.updated.is_empty(), "{again:?}");
    // Another branch, another commit, the same tree.
    let second = bad_commit(&s, "twice, again");
    push_raw(&s, &second, "odd2");
    let report = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert!(report.refused.iter().any(|(b, _)| b == "odd2"), "{report:?}");
    assert!(report.updated.iter().all(|(b, _)| b != "odd2"), "{report:?}");
    // The refused commit never resolves, so nothing can read its tree or build on it.
    for id in [&first, &second] {
        assert!(s.env.store.read_file(&Rev::Commit(id), "a.txt").is_err());
        assert!(s.env.store.write_change(&Rev::Commit(id), &[("b", Some(b"b"))], "on it", &p).is_err());
    }
}

#[test]
fn every_refused_tip_keeps_its_own_ref() {
    let s = setup();
    let p = prov("a");
    let first = bad_commit(&s, "first bad");
    push_raw(&s, &first, "odd");
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    // An unrelated replacement of the branch, refused as well.
    let second = bad_commit(&s, "second bad");
    push_raw(&s, &second, "odd");
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    for id in [&first, &second] {
        assert_eq!(bridge(&s).out(&["rev-parse", &format!("refs/loom/refused/remotes/origin/odd/{id}")]), *id);
    }
}

#[test]
fn a_branch_whose_name_a_kept_tracking_ref_blocks_still_arrives() {
    let s = setup();
    let p = prov("a");
    s.teammate.git(&["checkout", "--quiet", "-b", "topic"]);
    let topic = s.teammate.commit(&[("t.txt", "t\n")], "topic");
    s.teammate.git(&["push", "--quiet", "origin", "topic"]);
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    s.teammate.git(&["push", "--quiet", "origin", "--delete", "topic"]);
    // The teammate's clone lets go of `topic` too, so it can name a branch `topic/sub`.
    s.teammate.git(&["checkout", "--quiet", "main"]);
    s.teammate.git(&["branch", "--quiet", "-D", "topic"]);
    s.teammate.git(&["fetch", "--quiet", "--prune", "origin"]);
    s.teammate.git(&["checkout", "--quiet", "-b", "topic/sub"]);
    let sub = s.teammate.commit(&[("s.txt", "s\n")], "sub");
    s.teammate.git(&["push", "--quiet", "origin", "topic/sub"]);
    let report = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert_eq!(report.updated, vec![("topic/sub".to_string(), sub.clone())]);
    assert_eq!(bridge(&s).out(&["rev-parse", &format!("refs/loom/displaced/remotes/origin/topic/{topic}")]), topic);
    assert_eq!(s.env.store.read_file(&Rev::Commit(&topic), "t.txt").unwrap().unwrap(), b"t\n");
}
