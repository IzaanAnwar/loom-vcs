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

/// A store that pushed `work` (one change on top of `main`) and a teammate who has it checked out.
fn shared_branch() -> (Setup, String, String) {
    let s = setup();
    let p = prov("a");
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let main = bridge(&s).out(&["rev-parse", "refs/remotes/origin/main"]);
    let mine = s.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"1\n"))], "work", &p).unwrap();
    s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&mine.commit_id), &[], &p).unwrap();
    s.teammate.git(&["fetch", "--quiet", "origin"]);
    s.teammate.git(&["checkout", "--quiet", "-b", "work", "origin/work"]);
    (s, main, mine.commit_id)
}

#[test]
fn a_push_that_builds_on_a_teammates_commit_is_sent_and_no_later_push_may_drop_it() {
    let (s, main, mine) = shared_branch();
    let p = prov("a");
    let theirs = s.teammate.commit(&[("t.txt", "theirs\n")], "fixup");
    s.teammate.git(&["push", "--quiet", "origin", "work"]);
    let store = &s.env.store;
    let push = |commit: &str| store.push("origin", &url(&s.remote), "work", &Rev::Commit(commit), &[], &p);
    let write = |parent: &str, text: &str| {
        store.write_change(&Rev::Commit(parent), &[("w.txt", Some(text.as_bytes()))], text, &p).unwrap().commit_id
    };
    store.fetch("origin", &url(&s.remote), &p).unwrap();

    // Beside their commit, not on top of it.
    let beside = write(&mine, "beside");
    let err = push(&beside).unwrap_err().to_string();
    assert!(err.contains("moved on origin") && err.contains(&theirs), "{err}");
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()));

    let on_top = write(&theirs, "on top");
    assert_eq!(push(&on_top).unwrap().replaced.as_deref(), Some(theirs.as_str()));
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(on_top.as_str()));

    // loom vcs published the newest head itself, but their commit is still under it.
    for rewrite in [write(&main, "rewritten"), write(&mine, "rewritten too")] {
        let err = push(&rewrite).unwrap_err().to_string();
        assert!(err.contains(&theirs), "{err}");
    }
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(on_top.as_str()));
    // Its own commit on top of theirs may still change.
    let again = write(&theirs, "on top, rewritten");
    push(&again).unwrap();
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(again.as_str()));

    // The teammate replaces their own commit; only what the branch holds now counts.
    s.teammate.git(&["reset", "--quiet", "--hard", &mine]);
    let instead = s.teammate.commit(&[("t.txt", "better\n")], "fixup, again");
    push_raw(&s, &instead, "work");
    store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert!(push(&again).unwrap_err().to_string().contains(&instead));
    push(&write(&instead, "on top of the new one")).unwrap();
}

#[test]
fn a_teammates_push_not_fetched_yet_is_never_overwritten_even_by_a_commit_that_could_contain_it() {
    let (s, _, mine) = shared_branch();
    let p = prov("a");
    let theirs = s.teammate.commit(&[("t.txt", "theirs\n")], "fixup");
    s.teammate.git(&["push", "--quiet", "origin", "work"]);
    let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(b"2\n"))];
    let next = s.env.store.write_change(&Rev::Commit(&mine), files, "next", &p).unwrap();
    let err = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&next.commit_id), &[], &p);
    assert!(err.unwrap_err().to_string().contains("moved on origin"));
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()));
}

#[test]
fn a_branch_a_teammate_made_at_this_stores_own_commit_is_not_claimed() {
    let (s, main, mine) = shared_branch();
    let p = prov("a");
    // They start their branch from the pushed commit and push it before adding anything.
    s.teammate.git(&["push", "--quiet", "origin", "work:refs/heads/theirs"]);
    let store = &s.env.store;
    let push = |branch: &str, commit: &str| {
        store.push("origin", &url(&s.remote), branch, &Rev::Commit(commit), &[], &p).map_err(|e| e.to_string())
    };
    let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(b"2\n"))];
    let rewrite = store.write_change(&Rev::Commit(&main), files, "work v2", &p).unwrap().commit_id;
    for commit in [&mine, &rewrite, &mine] {
        assert!(push("theirs", commit).unwrap_err().contains("did not create"));
    }
    assert_eq!(remote_head(&s.remote, "theirs").as_deref(), Some(mine.as_str()));

    // On a branch this store did create, a head they put there is theirs too, whatever commit it is.
    push("other", &rewrite).unwrap();
    s.teammate.git(&["fetch", "--quiet", "origin"]);
    s.teammate.git(&["push", "--quiet", "--force", "origin", "origin/other:refs/heads/work"]);
    let err = push("work", &rewrite).unwrap_err();
    assert!(err.contains("someone else already put it"), "{err}");
    let third = store.write_change(&Rev::Commit(&main), files, "work v3", &p).unwrap().commit_id;
    assert!(push("work", &third).unwrap_err().contains("moved on origin"));
    store.fetch("origin", &url(&s.remote), &p).unwrap();
    push("work", &rewrite).unwrap();
    assert!(push("work", &third).unwrap_err().contains(&rewrite));
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(rewrite.as_str()));
}

#[test]
fn a_branch_named_under_an_earlier_pushed_branch_is_pushed_and_recorded() {
    let s = setup();
    let p = prov("a");
    let root = s.env.store.root_commit_id();
    let change = |text: &str| {
        let files: &[(&str, Option<&[u8]>)] = &[("f", Some(text.as_bytes()))];
        s.env.store.write_change(&Rev::Commit(&root), files, text, &p).unwrap().commit_id
    };
    let push = |branch: &str, commit: &str| {
        s.env.store.push("origin", &url(&s.remote), branch, &Rev::Commit(commit), &[], &p).unwrap()
    };
    let (topic, sub, sub2, back) = (change("topic"), change("sub"), change("sub 2"), change("back"));
    push("topic", &topic);
    s.teammate.git(&["push", "--quiet", "origin", "--delete", "topic"]);
    push("topic/sub", &sub);
    assert_eq!(bridge(&s).out(&["rev-parse", "refs/remotes/origin/topic/sub"]), sub);
    assert_eq!(bridge(&s).out(&["rev-parse", &format!("refs/loom/displaced/remotes/origin/topic/{topic}")]), topic);
    assert_eq!(push("topic/sub", &sub2).replaced.as_deref(), Some(sub.as_str()), "recorded, so it may be updated");
    // And the other way round.
    s.teammate.git(&["push", "--quiet", "origin", "--delete", "topic/sub"]);
    s.teammate.git(&["push", "--quiet", "origin", "main:refs/heads/other"]);
    let err = s.env.store.push("origin", &url(&s.remote), "topic", &Rev::Commit(&back), &[], &p);
    assert!(err.is_err(), "a deleted branch is not recreated over the lease");
    assert_eq!(remote_head(&s.remote, "topic"), None);
}

#[test]
fn a_staging_ref_left_by_a_killed_fetch_is_taken_in_and_blocks_nothing() {
    let s = setup();
    let p = prov("a");
    s.teammate.git(&["checkout", "--quiet", "-b", "topic/sub"]);
    let sub = s.teammate.commit(&[("s.txt", "s\n")], "sub");
    s.teammate.git(&["push", "--quiet", "origin", "topic/sub"]);
    // What a fetch killed right after its transfer left, from when the remote had a branch `topic`.
    let left = s.teammate.commit(&[("t.txt", "t\n")], "topic");
    let into = format!("{left}:refs/loom/incoming/remotes/origin/topic");
    s.teammate.git(&["push", "--quiet", &s.env.store.git_dir().display().to_string(), &into]);
    let report = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    for (branch, id) in [("topic", &left), ("topic/sub", &sub)] {
        assert!(report.updated.contains(&(branch.to_string(), id.clone())), "{report:?}");
        s.env.store.show(&Rev::Commit(id)).unwrap();
    }
}

#[test]
fn a_full_check_reports_a_tree_the_engine_cannot_read_only_where_the_engine_sees_it() {
    let s = setup();
    let p = prov("a");
    let full = || s.env.store.fsck(loom_vcs_core::engine::FsckDepth::Full).unwrap().problems;
    let bad = bad_commit(&s, "twice");
    push_raw(&s, &bad, "odd");
    assert_eq!(s.env.store.fetch("origin", &url(&s.remote), &p).unwrap().refused.len(), 1);
    assert_eq!(full(), Vec::<String>::new(), "kept aside, not damage");
    bridge(&s).git(&["update-ref", "refs/remotes/origin/odd", &bad]);
    let problems = full();
    assert!(problems.iter().any(|p| p.contains("twice")), "{problems:?}");
}

#[test]
fn a_fetched_tree_git_calls_unsorted_is_not_damage() {
    let s = setup();
    let blob = s.teammate.out(&["rev-parse", "HEAD:a.txt"]);
    let mut raw = vec![];
    for name in ["z", "a"] {
        raw.extend_from_slice(format!("100644 {name}\0").as_bytes());
        raw.extend((0..20).map(|i| u8::from_str_radix(&blob[i * 2..i * 2 + 2], 16).unwrap()));
    }
    let tree = s.teammate.git_stdin(&["hash-object", "-t", "tree", "-w", "--literally", "--stdin"], &raw);
    let commit = s.teammate.out(&["commit-tree", &tree, "-p", "HEAD", "-m", "unsorted"]);
    push_raw(&s, &commit, "unsorted");
    assert!(s.env.store.fetch("origin", &url(&s.remote), &prov("a")).unwrap().refused.is_empty());
    assert_eq!(s.env.store.read_file(&Rev::Commit(&commit), "z").unwrap().unwrap(), b"a\n");
    let report = s.env.store.fsck(loom_vcs_core::engine::FsckDepth::Full).unwrap();
    assert_eq!(report.problems, Vec::<String>::new());
}

#[test]
fn a_branch_set_back_to_the_published_head_is_this_stores_again() {
    let s = setup();
    let p = prov("a");
    let store = &s.env.store;
    store.fetch("origin", &url(&s.remote), &p).unwrap();
    let main = bridge(&s).out(&["rev-parse", "refs/remotes/origin/main"]);
    let wc = s.env.wc_path("w");
    store.add_working_copy("w", &wc, Some(&Rev::Commit(&main)), &p).unwrap();
    let first = store.describe("w", "work", &p).unwrap();
    let push = |commit: &str| store.push("origin", &url(&s.remote), "work", &Rev::Commit(commit), &[], &p);
    push(&first.commit_id).unwrap();
    s.teammate.git(&["fetch", "--quiet", "origin"]);
    let theirs = s.teammate.commit(&[("t.txt", "t\n")], "put there by mistake");
    push_raw(&s, &theirs, "work");
    store.fetch("origin", &url(&s.remote), &p).unwrap();
    let next = store.describe("w", "work, edited since", &p).unwrap();
    push_raw(&s, &first.commit_id, "work");
    store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert_eq!(store.change_commits(&next.change_id).unwrap(), vec![next.commit_id.clone()], "not shown as divergent");
    push(&next.commit_id).unwrap();
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(next.commit_id.as_str()));
}

#[test]
fn a_fetch_and_a_push_of_one_remote_never_read_each_others_half_written_records() {
    use std::sync::mpsc;
    let s = setup();
    let p = prov("a");
    let files: &[(&str, Option<&[u8]>)] = &[("f", Some(b"x"))];
    let change = s.env.store.write_change(&Rev::Commit(&s.env.store.root_commit_id()), files, "c", &p).unwrap();
    // Held as by another process in the middle of a fetch or push.
    let held = std::fs::File::create(s.env.store.git_dir().join("loom-remote-origin.lock")).unwrap();
    held.lock().unwrap();
    let (done, finished) = mpsc::channel();
    std::thread::scope(|scope| {
        for (push, store) in [(true, s.env.reopen()), (false, s.env.reopen())] {
            let (done, url, p, id) = (done.clone(), url(&s.remote), &p, &change.commit_id);
            scope.spawn(move || {
                let ok = if push {
                    store.push("origin", &url, "work", &Rev::Commit(id), &[], p).is_ok()
                } else {
                    store.fetch("origin", &url, p).is_ok()
                };
                done.send(ok).unwrap();
            });
        }
        let early = finished.recv_timeout(std::time::Duration::from_millis(1500));
        let remote = remote_head(&s.remote, "work");
        held.unlock().unwrap();
        assert!(early.is_err() && remote.is_none(), "one went ahead: {early:?}, {remote:?}");
        assert!(finished.recv().unwrap() && finished.recv().unwrap());
    });
    assert_eq!(remote_head(&s.remote, "work"), Some(change.commit_id));
}
