//! The fake GitHub does to a repository what GitHub does: the three landing styles, retargeting, branch deletion,
//! "Update branch" merge commits and native stack rebases.

use loom_vcs_fixtures::git::Repo;
use loom_vcs_fixtures::github::{FakeGitHub, MergeMethod};
use serde_json::json;

const REPO: &str = "acme/widgets";

struct World {
    _dir: tempfile::TempDir,
    work: Repo,
    remote: Repo,
    gh: FakeGitHub,
}

/// A remote with `main` (base.txt) and branches pushed from a work clone.
fn world() -> World {
    let dir = loom_vcs_fixtures::scratch();
    let remote = Repo::init_bare(&dir.path().join("remote.git"));
    let work = Repo::init(&dir.path().join("work"));
    work.commit(&[("base.txt", "base\n")], "base");
    work.git(&["remote", "add", "origin", &remote.path.display().to_string()]);
    work.git(&["push", "--quiet", "origin", "main"]);
    let gh = FakeGitHub::start();
    gh.add_repo(REPO, &remote.path);
    World { _dir: dir, work, remote, gh }
}

impl World {
    /// Commits files on a new branch from `from` and pushes it.
    fn branch(&self, name: &str, from: &str, commits: &[(&str, &str)]) -> String {
        self.work.git(&["checkout", "--quiet", "-B", name, from]);
        for (file, content) in commits {
            self.work.commit(&[(file, content)], &format!("add {file}"));
        }
        self.work.git(&["push", "--quiet", "--force", "origin", name]);
        self.work.out(&["rev-parse", "HEAD"])
    }

    fn remote_out(&self, args: &[&str]) -> String {
        self.remote.out(args)
    }

    fn main(&self) -> String {
        self.gh.branch_sha(REPO, "main").unwrap()
    }
}

#[test]
fn pull_requests_are_created_read_listed_and_validated_over_http() {
    let w = world();
    w.branch("feature", "main", &[("f.txt", "f\n")]);
    let (status, pr) = w.gh.request(
        "POST",
        "/repos/acme/widgets/pulls",
        Some(&json!({"title": "Add f", "head": "feature", "base": "main", "body": "Work: X-1"})),
    );
    assert_eq!(status, 201);
    assert_eq!(pr["number"], 1);
    assert_eq!(pr["mergeable"], true);
    assert_eq!(pr["head"]["ref"], "feature");
    let (status, _) = w.gh.request(
        "POST",
        "/repos/acme/widgets/pulls",
        Some(&json!({"title": "again", "head": "feature", "base": "main"})),
    );
    assert_eq!(status, 422, "one open pull request per head and base");
    let (status, _) =
        w.gh.request("POST", "/repos/acme/widgets/pulls", Some(&json!({"title": "x", "head": "nope", "base": "main"})));
    assert_eq!(status, 422);
    let (status, list) = w.gh.request("GET", "/repos/acme/widgets/pulls?state=open&head=acme:feature", None);
    assert_eq!(status, 200);
    assert_eq!(list.as_array().unwrap().len(), 1);
    let (status, got) = w.gh.request("GET", "/repos/acme/widgets/pulls/1", None);
    assert_eq!((status, got["body"].as_str()), (200, Some("Work: X-1")));
    assert_eq!(w.gh.request("GET", "/repos/acme/widgets/pulls/9", None).0, 404);
}

#[test]
fn a_merge_commit_lands_the_head_as_its_second_parent() {
    let w = world();
    let head = w.branch("feature", "main", &[("f.txt", "f\n"), ("g.txt", "g\n")]);
    let before = w.main();
    w.gh.create_pr(REPO, "Add f and g", "feature", "main").unwrap();
    let (status, out) =
        w.gh.request("PUT", "/repos/acme/widgets/pulls/1/merge", Some(&json!({"merge_method": "merge"})));
    assert_eq!(status, 200);
    let merged = out["sha"].as_str().unwrap().to_string();
    assert_eq!(w.main(), merged);
    assert_eq!(w.remote_out(&["rev-parse", &format!("{merged}^1")]), before);
    assert_eq!(w.remote_out(&["rev-parse", &format!("{merged}^2")]), head);
    assert!(w.remote_out(&["log", "-1", "--format=%s", &merged]).starts_with("Merge pull request #1 from feature"));
    let pr = w.gh.pr(REPO, 1);
    assert!(pr.merged && !pr.open);
    assert_eq!(pr.merge_commit_sha.as_deref(), Some(merged.as_str()));
}

#[test]
fn a_squash_lands_one_new_commit_with_the_pull_request_title() {
    let w = world();
    w.branch("feature", "main", &[("f.txt", "f\n"), ("g.txt", "g\n")]);
    let before = w.main();
    w.gh.create_pr(REPO, "Add f and g", "feature", "main").unwrap();
    let merged = w.gh.merge(REPO, 1, MergeMethod::Squash).unwrap();
    assert_eq!(w.remote_out(&["rev-list", "--count", &format!("{before}..{merged}")]), "1");
    assert_eq!(w.remote_out(&["log", "-1", "--format=%s", &merged]), "Add f and g (#1)");
    assert_eq!(w.remote_out(&["log", "-1", "--format=%cn <%ce>", &merged]), "GitHub <noreply@github.com>");
    assert_eq!(w.remote_out(&["ls-tree", "--name-only", &merged]), "base.txt\nf.txt\ng.txt");
}

#[test]
fn a_rebase_merge_rewrites_every_commit_keeping_authors() {
    let w = world();
    let head = w.branch("feature", "main", &[("f.txt", "f\n"), ("g.txt", "g\n")]);
    // main moves, so the rebase has to make new commits.
    let main_moved = w.branch("main", "main", &[("m.txt", "m\n")]);
    w.gh.create_pr(REPO, "Add f and g", "feature", "main").unwrap();
    let merged = w.gh.merge(REPO, 1, MergeMethod::Rebase).unwrap();
    assert_eq!(w.remote_out(&["rev-list", "--count", &format!("{main_moved}..{merged}")]), "2");
    assert_ne!(merged, head);
    assert_eq!(
        w.remote_out(&["log", "-2", "--format=%an|%cn|%s", &merged]),
        "Fixture Author|GitHub|add g.txt\nFixture Author|GitHub|add f.txt"
    );
}

#[test]
fn a_stale_head_or_a_conflict_refuses_the_merge() {
    let w = world();
    let head = w.branch("feature", "main", &[("base.txt", "feature\n")]);
    w.branch("main", "main", &[("base.txt", "main\n")]);
    w.gh.create_pr(REPO, "conflicts", "feature", "main").unwrap();
    let (status, _) = w.gh.request(
        "PUT",
        "/repos/acme/widgets/pulls/1/merge",
        Some(&json!({"merge_method": "squash", "sha": "0000000000000000000000000000000000000000"})),
    );
    assert_eq!(status, 409);
    let (status, pr) = w.gh.request("GET", "/repos/acme/widgets/pulls/1", None);
    assert_eq!((status, pr["mergeable"].as_bool()), (200, Some(false)));
    let (status, _) =
        w.gh.request("PUT", "/repos/acme/widgets/pulls/1/merge", Some(&json!({"merge_method": "merge", "sha": head})));
    assert_eq!(status, 405);
    assert!(w.gh.pr(REPO, 1).open);
}

#[test]
fn retargeting_and_deleting_branches_follow_github() {
    let w = world();
    w.branch("one", "main", &[("1.txt", "1\n")]);
    w.branch("two", "one", &[("2.txt", "2\n")]);
    w.branch("lonely", "main", &[("l.txt", "l\n")]);
    w.branch("on-lonely", "lonely", &[("ol.txt", "ol\n")]);
    w.gh.create_pr(REPO, "one", "one", "main").unwrap();
    w.gh.create_pr(REPO, "two", "two", "one").unwrap();
    w.gh.create_pr(REPO, "on lonely", "on-lonely", "lonely").unwrap();

    let (status, pr) = w.gh.request("PATCH", "/repos/acme/widgets/pulls/2", Some(&json!({"base": "main"})));
    assert_eq!((status, pr["base"]["ref"].as_str()), (200, Some("main")));
    w.gh.retarget(REPO, 2, "one").unwrap();

    // Merged, then deleted: the pull request above moves to the merged one's base.
    w.gh.merge(REPO, 1, MergeMethod::Squash).unwrap();
    assert_eq!(w.gh.request("DELETE", "/repos/acme/widgets/git/refs/heads/one", None).0, 204);
    assert_eq!(w.gh.pr(REPO, 2).base, "main");
    assert!(w.gh.branch_sha(REPO, "one").is_none());

    // Deleted unmerged: the pull requests on it are closed.
    w.gh.delete_branch(REPO, "lonely").unwrap();
    assert!(!w.gh.pr(REPO, 3).open);
    assert_eq!(w.gh.request("DELETE", "/repos/acme/widgets/git/refs/heads/lonely", None).0, 422);
}

#[test]
fn auto_delete_on_merge_retargets_the_next_pull_request() {
    let w = world();
    w.branch("one", "main", &[("1.txt", "1\n")]);
    w.branch("two", "one", &[("2.txt", "2\n")]);
    w.gh.set_delete_branch_on_merge(REPO, true);
    w.gh.create_pr(REPO, "one", "one", "main").unwrap();
    w.gh.create_pr(REPO, "two", "two", "one").unwrap();
    w.gh.merge(REPO, 1, MergeMethod::Merge).unwrap();
    assert!(w.gh.branch_sha(REPO, "one").is_none());
    assert_eq!(w.gh.pr(REPO, 2).base, "main");
}

#[test]
fn update_branch_merges_the_base_into_the_head() {
    let w = world();
    let head = w.branch("feature", "main", &[("f.txt", "f\n")]);
    let main = w.branch("main", "main", &[("m.txt", "m\n")]);
    w.gh.create_pr(REPO, "f", "feature", "main").unwrap();
    let (status, _) = w.gh.request("PUT", "/repos/acme/widgets/pulls/1/update-branch", None);
    assert_eq!(status, 202);
    let new_head = w.gh.branch_sha(REPO, "feature").unwrap();
    assert_eq!(w.remote_out(&["rev-parse", &format!("{new_head}^1")]), head);
    assert_eq!(w.remote_out(&["rev-parse", &format!("{new_head}^2")]), main);
    assert_eq!(w.remote_out(&["log", "-1", "--format=%s", &new_head]), "Merge branch 'main' into feature");
}

#[test]
fn a_native_stack_is_rebased_by_github_after_its_bottom_lands() {
    let w = world();
    let a = w.branch("a", "main", &[("a.txt", "a\n")]);
    let b = w.branch("b", "a", &[("b.txt", "b\n")]);
    let c = w.branch("c", "b", &[("c.txt", "c\n")]);
    w.gh.create_pr(REPO, "a", "a", "main").unwrap();
    w.gh.create_pr(REPO, "b", "b", "a").unwrap();
    w.gh.create_pr(REPO, "c", "c", "b").unwrap();
    w.gh.create_stack(REPO, &[1, 2, 3]);
    let landed = w.gh.merge(REPO, 1, MergeMethod::Squash).unwrap();

    let (b2, c2) = (w.gh.branch_sha(REPO, "b").unwrap(), w.gh.branch_sha(REPO, "c").unwrap());
    assert_ne!(b2, b, "GitHub force-updated the branch above");
    assert_ne!(c2, c);
    assert_eq!(w.remote_out(&["rev-parse", &format!("{b2}^")]), landed, "b sits on the squash commit");
    assert_eq!(w.remote_out(&["rev-parse", &format!("{c2}^")]), b2);
    assert_eq!(w.gh.pr(REPO, 2).base, "main");
    assert_eq!(w.gh.pr(REPO, 3).base, "b");
    let a_still_below = w.remote.command().args(["merge-base", "--is-ancestor", &a, &b2]).status().unwrap().success();
    assert!(!a_still_below, "the original a commit is gone from b");
    assert_eq!(w.remote_out(&["ls-tree", "--name-only", &c2]), "a.txt\nb.txt\nbase.txt\nc.txt");
}
