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

    // The branch comes back rewritten: what it held before stays, reachable and whole.
    s.teammate.git(&["reset", "--quiet", "--hard", "main"]);
    s.teammate.commit(&[("f.txt", "f3\n")], "feature, again");
    s.teammate.git(&["push", "--quiet", "origin", "feature"]);
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    assert!(s.env.store.visible_heads().unwrap().contains(&moved));
    assert_eq!(s.env.store.fsck(loom_vcs_core::engine::FsckDepth::Full).unwrap().problems, Vec::<String>::new());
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

    // The change is rewritten; the push drops only what this store wrote.
    let second = s.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"2\n"))], "work v2", &p).unwrap();
    let pushed = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&second.commit_id), &[], &p).unwrap();
    assert_eq!(pushed.replaced.as_deref(), Some(first.commit_id.as_str()));
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(second.commit_id.as_str()));
    let kept = format!("refs/loom-vcs/keep/work/{}", first.commit_id);
    assert_eq!(bridge(&s).out(&["rev-parse", &kept]), first.commit_id, "the old head is kept");
    // Pushing what is already there changes nothing.
    let again = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&second.commit_id), &[], &p).unwrap();
    assert_eq!(again.replaced, None);
    assert_eq!(s.env.store.fetch("origin", &url(&s.remote), &p).unwrap().updated, vec![], "a push is seen already");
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
    let message = err.expect_err("a commit this store does not have").to_string();
    assert!(message.contains(&theirs) && message.contains("does not have"), "{message}");
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()), "their push survives");

    // A fetch brings their push in; it does not make the rewrite safe.
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let err = s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&rewrite.commit_id), &[], &p);
    let message = err.expect_err("still their work on top").to_string();
    assert!(message.contains("someone else put there") && message.contains(&theirs), "{message}");
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()), "their push still survives");
}

#[test]
fn a_branch_someone_else_made_takes_what_builds_on_it_and_loses_nothing() {
    let s = setup();
    let p = prov("a");
    let main = s.teammate.out(&["rev-parse", "main"]);
    s.teammate.git(&["checkout", "--quiet", "-b", "theirs"]);
    for n in 0..7 {
        s.teammate.commit(&[("t.txt", &n.to_string())], "their branch");
    }
    let theirs = s.teammate.out(&["rev-parse", "HEAD"]);
    s.teammate.git(&["push", "--quiet", "origin", "theirs"]);
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let write = |parent: &str, text: &str| {
        let files: &[(&str, Option<&[u8]>)] = &[("m.txt", Some(text.as_bytes()))];
        s.env.store.write_change(&Rev::Commit(parent), files, text, &p).unwrap().commit_id
    };
    let push = |id: &str| s.env.store.push("origin", &url(&s.remote), "theirs", &Rev::Commit(id), &[], &p);
    let message = push(&write(&main, "beside")).unwrap_err().to_string();
    assert!(message.contains(&theirs), "{message}");
    assert_eq!(remote_head(&s.remote, "theirs").as_deref(), Some(theirs.as_str()));

    let on_top = write(&theirs, "on top");
    assert_eq!(push(&on_top).unwrap().replaced.as_deref(), Some(theirs.as_str()));
    assert_eq!(remote_head(&s.remote, "theirs").as_deref(), Some(on_top.as_str()));
    let kept = bridge(&s).out(&["for-each-ref", "refs/loom-vcs/keep/"]);
    assert_eq!(kept, "", "nothing was dropped, so there is nothing to keep");

    // The head is this store's now, but not what is under it.
    let message = push(&write(&main, "beside, again")).unwrap_err().to_string();
    assert!(message.contains(&theirs) && message.contains("and 2 more") && !message.contains(&on_top), "{message}");
    assert_eq!(remote_head(&s.remote, "theirs").as_deref(), Some(on_top.as_str()));
}

#[test]
fn a_branch_someone_deleted_is_made_again() {
    let s = setup();
    let p = prov("a");
    s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
    let main = bridge(&s).out(&["rev-parse", "refs/remotes/origin/main"]);
    let work = s.env.store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"1\n"))], "work", &p).unwrap();
    s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&work.commit_id), &[], &p).unwrap();
    s.teammate.git(&["push", "--quiet", "origin", "--delete", "work"]);
    s.env.store.push("origin", &url(&s.remote), "work", &Rev::Commit(&work.commit_id), &[], &p).unwrap();
    assert_eq!(remote_head(&s.remote, "work"), Some(work.commit_id), "the remote was asked, not a record");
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
    // `a/b` and `c` would be the same tracking branch as `a` and `b/c`.
    assert!(s.env.store.push("a/b", &url(&s.remote), "c", &Rev::Commit(&c.commit_id), &[], &p).is_err());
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
    assert_eq!(bridge(&s).out(&["rev-parse", &format!("refs/loom-vcs/refused/remotes/origin/odd/{commit}")]), commit);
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
        assert_eq!(bridge(&s).out(&["rev-parse", &format!("refs/loom-vcs/refused/remotes/origin/odd/{id}")]), *id);
    }
}

#[test]
fn a_branch_named_under_a_deleted_one_arrives_and_is_pushed_to() {
    let s = setup();
    let p = prov("a");
    let store = &s.env.store;
    let push_main = |branch: &str| s.teammate.git(&["push", "--quiet", "origin", &format!("main:refs/heads/{branch}")]);
    push_main("topic");
    store.fetch("origin", &url(&s.remote), &p).unwrap();
    s.teammate.git(&["push", "--quiet", "origin", "--delete", "topic"]);
    push_main("topic/sub");
    let main = s.teammate.out(&["rev-parse", "main"]);
    assert_eq!(store.fetch("origin", &url(&s.remote), &p).unwrap().updated, vec![("topic/sub".into(), main.clone())]);
    let change = |text: &str| {
        let files: &[(&str, Option<&[u8]>)] = &[("f", Some(text.as_bytes()))];
        store.write_change(&Rev::Commit(&main), files, text, &p).unwrap().commit_id
    };
    for (branch, gone) in [("topic/sub/deep", "topic/sub"), ("topic", "topic/sub/deep")] {
        s.teammate.git(&["push", "--quiet", "origin", "--delete", gone]);
        for text in ["one", "another"] {
            let id = change(&format!("{branch} {text}"));
            store.push("origin", &url(&s.remote), branch, &Rev::Commit(&id), &[], &p).unwrap();
            assert_eq!(remote_head(&s.remote, branch), Some(id));
        }
    }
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
    assert!(err.contains("someone else put there") && err.contains(&theirs), "{err}");
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()));

    let on_top = write(&theirs, "on top");
    assert_eq!(push(&on_top).unwrap().replaced.as_deref(), Some(theirs.as_str()));
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(on_top.as_str()));

    // loom-vcs published the newest head itself, but their commit is still under it.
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
    assert!(err.unwrap_err().to_string().contains("does not have"));
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()));
}

#[test]
fn a_branch_a_teammate_made_at_this_stores_own_commit_never_loses_it() {
    let (s, main, mine) = shared_branch();
    let p = prov("a");
    s.teammate.git(&["push", "--quiet", "origin", "work:refs/heads/theirs"]);
    let store = &s.env.store;
    let push = |commit: &str| store.push("origin", &url(&s.remote), "theirs", &Rev::Commit(commit), &[], &p);
    let write = |parent: &str, text: &str| {
        store.write_change(&Rev::Commit(parent), &[("w.txt", Some(text.as_bytes()))], text, &p).unwrap().commit_id
    };
    // Finding its own commit there is not having pushed it.
    for commit in [&write(&main, "rewritten"), &mine, &write(&main, "rewritten too")] {
        assert_eq!(push(commit).is_ok(), *commit == mine);
    }
    assert_eq!(remote_head(&s.remote, "theirs").as_deref(), Some(mine.as_str()));
    // Building on it does not make it this store's push either.
    push(&write(&mine, "on top")).unwrap();
    assert!(push(&write(&main, "rewritten at last")).unwrap_err().to_string().contains(&mine));
    let again = write(&mine, "on top, rewritten");
    push(&again).unwrap();
    assert_eq!(remote_head(&s.remote, "theirs"), Some(again));
}

#[test]
fn a_branch_a_teammate_moved_to_another_commit_of_this_store_never_loses_it() {
    // What a remote refused this store is no push of it either.
    for refused_before in [false, true] {
        let (s, _, mine) = shared_branch();
        let p = prov("a");
        let store = &s.env.store;
        let push = |branch: &str, id: &str| store.push("origin", &url(&s.remote), branch, &Rev::Commit(id), &[], &p);
        let write = |text: &str| {
            let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(text.as_bytes()))];
            store.write_change(&Rev::Commit(&mine), files, text, &p).unwrap().commit_id
        };
        let next = write("next");
        if refused_before {
            s.remote.git(&["config", "receive.denyNonFastForwards", "true"]);
            s.remote.git(&["config", "receive.maxInputSize", "1"]);
            let err = push("work", &next).unwrap_err().to_string();
            assert!(err.contains("nothing was pushed"), "{err}");
            s.remote.git(&["config", "--unset", "receive.maxInputSize"]);
            s.remote.git(&["config", "--unset", "receive.denyNonFastForwards"]);
        }
        push("preview", &next).unwrap();
        s.teammate.git(&["fetch", "--quiet", "origin"]);
        s.teammate.git(&["push", "--quiet", "origin", "origin/preview:refs/heads/work"]);
        for fetched in [false, true] {
            if fetched {
                store.fetch("origin", &url(&s.remote), &p).unwrap();
            }
            let err = push("work", &write("beside next")).unwrap_err().to_string();
            assert!(err.contains("someone else put there") && err.contains("Fetch, then"), "{err}");
            assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(next.as_str()), "fetched {fetched}");
        }
    }
}

#[test]
fn a_branch_a_teammate_put_back_to_an_earlier_commit_of_this_store_stays_there() {
    let (s, _, mine) = shared_branch();
    let p = prov("a");
    let store = &s.env.store;
    let push = |id: &str| store.push("origin", &url(&s.remote), "work", &Rev::Commit(id), &[], &p);
    let versions = ["v1", "v2", "v3"].map(|text| {
        let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(text.as_bytes()))];
        store.write_change(&Rev::Commit(&mine), files, text, &p).unwrap().commit_id
    });
    push(&versions[0]).unwrap();
    s.teammate.git(&["fetch", "--quiet", "origin"]);
    push(&versions[1]).unwrap();
    push_raw(&s, &versions[0], "work");
    let err = push(&versions[2]).unwrap_err().to_string();
    assert!(err.contains("someone else put there"), "{err}");
    assert_eq!(remote_head(&s.remote, "work").as_ref(), Some(&versions[0]));
}

#[test]
fn a_teammates_commit_stays_theirs_when_this_store_makes_the_very_same_one() {
    // Two stores with one clock, one person and one set of ids.
    let (s, other) = (setup(), Env::new(BackendKind::Git));
    let p = prov("a");
    let store = &s.env.store;
    let main = s.teammate.out(&["rev-parse", "main"]);
    other.store.authorize_local_remote(&s.remote.path).unwrap();
    for store in [store, &other.store] {
        store.fetch("origin", &url(&s.remote), &p).unwrap();
    }
    let push = |store: &loom_vcs_core::engine::Repo, id: &str| {
        store.push("origin", &url(&s.remote), "work", &Rev::Commit(id), &[], &p)
    };
    let write = |store: &loom_vcs_core::engine::Repo| {
        store.write_change(&Rev::Commit(&main), &[("w.txt", Some(b"w\n"))], "work", &p).unwrap().commit_id
    };
    push(store, &main).unwrap();
    let theirs = write(&other.store);
    push(&other.store, &theirs).unwrap();
    let bundle = other.dir.path().join("theirs.bundle");
    other.store.bundle_export(&Rev::Commit(&theirs), &[Rev::Commit(&main)], &bundle).unwrap();
    store.bundle_import(&bundle, &p).unwrap();

    let ours = write(store);
    let written = |id: &str| bridge(&s).out(&["show", "--no-patch", "--format=%T %P %an %ae %at %cn %ce %B", id]);
    assert_eq!(written(&ours), written(&theirs), "the same commit, but for its time");
    assert_ne!(ours, theirs);
    assert!(store.provenance(&Rev::Commit(&theirs)).unwrap().is_empty(), "this store did not write it");
    assert!(push(store, &ours).unwrap_err().to_string().contains(&theirs));
    assert_eq!(remote_head(&s.remote, "work"), Some(theirs));
}

#[test]
fn a_change_nobody_has_on_disk_as_it_is_now_is_not_pushed() {
    for sealed in [false, true] {
        let s = setup();
        let p = prov("a");
        let store = &s.env.store;
        store.fetch("origin", &url(&s.remote), &p).unwrap();
        let main = s.teammate.out(&["rev-parse", "main"]);
        let trunk = store.write_change(&Rev::Commit(&main), &[("t.txt", Some(b"t\n"))], "trunk", &p).unwrap().commit_id;
        let wc = s.env.wc_path("w");
        store.add_working_copy("w", &wc, Some(&Rev::Commit(&main)), &p).unwrap();
        loom_vcs_fixtures::write(&wc, "w.txt", "w\n");
        let change = store.snapshot("w", &wc, &p).unwrap().change.change_id;
        store.describe("w", "work", &p).unwrap();
        if sealed {
            store.new_change("w", &p).unwrap();
        }
        let push = || store.push("origin", &url(&s.remote), "work", &Rev::Change(&change), &[], &p);
        push().unwrap();
        let before = remote_head(&s.remote, "work");

        store.rebase(&Rev::Change(&change), &Rev::Commit(&trunk), &p).unwrap();
        let err = push().unwrap_err().to_string();
        assert!(err.contains("working copy w") && err.contains("loom-vcs update"), "{err}");
        // Saving is not updating.
        store.snapshot("w", &wc, &p).unwrap();
        assert!(push().is_err());
        assert_eq!(remote_head(&s.remote, "work"), before, "sealed {sealed}");
        store.update("w", &wc, &p).unwrap();
        push().unwrap();
        assert_ne!(remote_head(&s.remote, "work"), before, "sealed {sealed}");
    }
}

#[test]
fn a_rewrite_made_elsewhere_stays_theirs_when_this_store_makes_the_very_same_one() {
    // Two stores with one clock, one person and one set of ids, which both rebase the same commit.
    let (s, other) = (setup(), Env::new(BackendKind::Git));
    let p = prov("a");
    let store = &s.env.store;
    let onto = s.teammate.commit(&[("o.txt", "o\n")], "onto");
    s.teammate.git(&["checkout", "--quiet", "-b", "work", "HEAD~1"]);
    let old = s.teammate.commit(&[("w.txt", "w\n")], "work");
    for (store, branches) in [(&other.store, &["main", "work", "work"][..]), (store, &["main", "work"])] {
        for branch in branches {
            store.import_git_ref(&s.teammate.path, &format!("refs/heads/{branch}"), branch, &p).unwrap();
        }
    }
    let rebase = |store: &loom_vcs_core::engine::Repo| {
        store.rebase(&Rev::Commit(&old), &Rev::Commit(&onto), &p).unwrap()[0].commit_id.clone()
    };
    let theirs = rebase(&other.store);
    let bundle = other.dir.path().join("theirs.bundle");
    other.store.bundle_export(&Rev::Commit(&theirs), &[], &bundle).unwrap();
    store.bundle_import(&bundle, &p).unwrap();
    let ours = rebase(store);
    let written = |id: &str| bridge(&s).out(&["show", "--no-patch", "--format=%T %P %an %ae %at %cn %ce %B", id]);
    assert_eq!(written(&ours), written(&theirs), "the same rewrite");
    assert_ne!(ours, theirs);

    let push = |commit: &str| store.push("origin", &url(&s.remote), "work", &Rev::Commit(commit), &[], &p);
    push(&theirs).unwrap();
    assert!(push(&ours).unwrap_err().to_string().contains(&theirs));
    assert_eq!(remote_head(&s.remote, "work"), Some(theirs));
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
fn a_branch_set_back_to_a_commit_of_this_store_shows_nothing_twice_and_takes_its_next_push() {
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
    let held = std::fs::File::create(s.env.store.git_dir().join("loom-vcs-remote-origin.lock")).unwrap();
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

#[test]
fn what_one_repository_was_sent_says_nothing_about_another() {
    let (s, main, mine) = shared_branch();
    let p = prov("a");
    let store = &s.env.store;
    // The same remote name now leads to a second repository, where a teammate made `work` at the commit both have.
    let second = Repo::init_bare(&s.env.dir.path().join("second.git"));
    s.teammate.git(&["push", "--quiet", &url(&second), &format!("{mine}:refs/heads/work")]);
    store.authorize_local_remote(&second.path).unwrap();
    let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(b"2\n"))];
    let rewrite = store.write_change(&Rev::Commit(&main), files, "work v2", &p).unwrap().commit_id;
    let pushed = store.push("origin", &url(&second), "work", &Rev::Commit(&rewrite), &[], &p);
    assert!(pushed.is_err(), "{pushed:?}");
    assert_eq!(remote_head(&second, "work").as_deref(), Some(mine.as_str()), "their branch is as they left it");
    // Where this store did push the branch, it still may.
    store.push("origin", &url(&s.remote), "work", &Rev::Commit(&rewrite), &[], &p).unwrap();
}

#[test]
fn branches_whose_names_differ_only_in_case_are_different_branches() {
    let s = setup();
    let p = prov("a");
    let store = &s.env.store;
    let root = store.root_commit_id();
    let change = |text: &str| {
        let files: &[(&str, Option<&[u8]>)] = &[("f", Some(text.as_bytes()))];
        store.write_change(&Rev::Commit(&root), files, text, &p).unwrap().commit_id
    };
    let (first, second) = (change("first"), change("second"));
    // Packed, the remote holds both names on any disk.
    let pack = || s.remote.git(&["pack-refs", "--all"]);
    store.push("origin", &url(&s.remote), "Topic", &Rev::Commit(&first), &[], &p).unwrap();
    pack();
    s.remote.git(&["update-ref", "refs/heads/topic", &first]);
    pack();
    let pushed = store.push("origin", &url(&s.remote), "topic", &Rev::Commit(&second), &[], &p);
    assert!(pushed.is_err(), "{pushed:?}");
    assert_eq!(remote_head(&s.remote, "topic").as_deref(), Some(first.as_str()));
    let heads = store.fetch("origin", &url(&s.remote), &p).unwrap().updated;
    assert!(heads.contains(&("topic".to_string(), first.clone())), "{heads:?}");
}

#[test]
fn a_file_url_opens_the_repository_that_was_authorized_for_it() {
    let s = setup();
    let p = prov("a");
    let root = s.env.store.root_commit_id();
    let c = s.env.store.write_change(&Rev::Commit(&root), &[("x", Some(b"x"))], "x", &p).unwrap().commit_id;
    let push = |url: &str, branch: &str| s.env.store.push("origin", url, branch, &Rev::Commit(&c), &[], &p);
    let dir = s.env.dir.path().canonicalize().unwrap();
    // git reads `%20` in a URL as a space, so this URL names the clone, not the bare repository beside it.
    let bare = Repo::init_bare(&dir.join("team%20repo"));
    let clone = Repo::init(&dir.join("team repo"));
    clone.commit(&[("a.txt", "a\n")], "first");
    let before = clone.out(&["for-each-ref"]);
    s.env.store.authorize_local_remote(&bare.path).unwrap();
    let literal = format!("file://{}", bare.path.display());
    assert!(push(&literal, "x").is_err());
    assert_eq!(clone.out(&["for-each-ref"]), before, "the clone's .git is untouched");
    push(&literal.replace('%', "%25"), "x").unwrap();
    push(&url(&bare), "y").unwrap();
    assert_eq!((remote_head(&bare, "x"), remote_head(&bare, "y")), (Some(c.clone()), Some(c.clone())));
    // Given a bare repository that holds a `.git`, git opens the `.git`.
    let inner = Repo::init(&dir.join("inner"));
    std::fs::rename(inner.path.join(".git"), bare.path.join(".git")).unwrap();
    assert!(push(&url(&bare), "z").is_err());
    assert!(s.env.store.authorize_local_remote(&bare.path).is_err());
    std::fs::remove_dir_all(bare.path.join(".git")).unwrap();
    Repo::init_bare(&bare.path.join(".git"));
    assert!(push(&url(&bare), "z").is_err(), "a bare one inside is another repository, not authorized");
}

#[test]
fn a_url_with_credentials_is_refused_and_no_message_repeats_a_url() {
    let s = setup();
    let p = prov("a");
    let root = s.env.store.root_commit_id();
    let c = s.env.store.write_change(&Rev::Commit(&root), &[("x", Some(b"x"))], "x", &p).unwrap().commit_id;
    let messages = |url: &str| {
        let push = s.env.store.push("origin", url, "x", &Rev::Commit(&c), &[], &p).unwrap_err();
        let fetch = s.env.store.fetch("origin", url, &p).unwrap_err();
        [push.to_string(), fetch.to_string()]
    };
    // Nothing listens there.
    for message in messages("https://user:s3cret@127.0.0.1:1/team/r.git") {
        assert!(message.contains("credentials") && !message.contains("s3cret"), "{message}");
    }
    for message in messages("https://127.0.0.1:1/team/r.git") {
        assert!(message.contains("origin") && !message.contains("team/r"), "{message}");
    }
    let gone = s.env.dir.path().join("gone.git");
    for message in messages(&gone.display().to_string()) {
        assert!(message.contains("not authorized") && !message.contains("gone"), "{message}");
    }
}

#[test]
fn a_branch_name_loom_vcs_cannot_represent_holds_up_no_other_branch() {
    let s = setup();
    let p = prov("a");
    let main = s.teammate.out(&["rev-parse", "main"]);
    let odd = s.teammate.commit(&[("o.txt", "o\n")], "odd");
    s.teammate.git(&["push", "--quiet", "origin", "main:refs/heads/odd"]);
    s.remote.git(&["pack-refs", "--all"]);
    // Packed, because not every disk takes such a name.
    let mut packed = b"# pack-refs with: peeled fully-peeled \n".to_vec();
    for (id, name) in [(&odd, &b"caf\xe9"[..]), (&main, b"main"), (&odd, b"odd")] {
        packed.extend([id.as_bytes(), b" refs/heads/", name, b"\n"].concat());
    }
    std::fs::write(s.remote.path.join("packed-refs"), packed).unwrap();
    for (round, expected) in [(1, vec!["main", "odd"]), (2, vec![])] {
        let report = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
        let mut branches: Vec<&str> = report.updated.iter().map(|(b, _)| b.as_str()).collect();
        branches.sort();
        assert_eq!(branches, expected, "fetch {round}");
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert!(report.refused[0].1.contains("not UTF-8"), "{report:?}");
    }
    // A name as long as git takes it, and one that is the directory of another.
    let long = format!("{}/{}", "A".repeat(120), "B".repeat(120));
    for name in [long.as_str(), "odd2/sub"] {
        s.teammate.git(&["push", "--quiet", "origin", &format!("main:refs/heads/{name}")]);
        let report = s.env.store.fetch("origin", &url(&s.remote), &p).unwrap();
        assert_eq!(report.updated, vec![(name.to_string(), odd.clone())]);
    }
}

#[test]
fn a_branch_a_teammate_deleted_and_made_again_keeps_their_commits() {
    let (s, main, mine) = shared_branch();
    let p = prov("a");
    let store = &s.env.store;
    s.teammate.git(&["push", "--quiet", "origin", "--delete", "work"]);
    let theirs = s.teammate.commit(&[("t.txt", "t\n")], "theirs, on the old head");
    s.teammate.git(&["push", "--quiet", "origin", "work"]);
    store.fetch("origin", &url(&s.remote), &p).unwrap();
    for parent in [&main, &mine] {
        let files: &[(&str, Option<&[u8]>)] = &[("w.txt", Some(b"2\n"))];
        let rewrite = store.write_change(&Rev::Commit(parent), files, "work v2", &p).unwrap().commit_id;
        assert!(store.push("origin", &url(&s.remote), "work", &Rev::Commit(&rewrite), &[], &p).is_err());
    }
    assert_eq!(remote_head(&s.remote, "work").as_deref(), Some(theirs.as_str()));
}
