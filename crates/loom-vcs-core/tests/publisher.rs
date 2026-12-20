//! What every write through the publisher keeps: no change of ours ever has two visible commits or shows an earlier
//! version again (I1), and no commit outside ours is rewritten (I2). A write that would break either publishes
//! nothing and says why.

mod common;

use std::collections::BTreeSet;
use std::path::Path;

use common::Env;
use loom_vcs_core::Error;
use loom_vcs_core::engine::{BackendKind, ChangeInfo, JjHistory, Provenance, Repo, Rev};
use loom_vcs_core::lanes::history::{Carry, ChangeTree, Edit, File, History, Published};
use loom_vcs_core::lanes::ids::ChangeId;
use loom_vcs_fixtures::git;

fn prov() -> Provenance {
    common::prov("writer")
}

/// What the tests below do with a store.
trait Writes {
    fn root(&self) -> String;
    fn write(&self, parent: &str, path: &str, text: &str) -> ChangeInfo;
    /// A commit someone else's repository made, imported: one this store did not write.
    fn theirs(&self, name: &str) -> ChangeInfo;
    /// What a refused write must leave as it was.
    fn state(&self) -> (String, Vec<String>);
    fn current(&self, change: &ChangeInfo) -> Option<String>;
}

impl Writes for Env {
    fn root(&self) -> String {
        self.store.root_commit_id()
    }

    fn write(&self, parent: &str, path: &str, text: &str) -> ChangeInfo {
        self.store.write_change(&Rev::Commit(parent), &[(path, Some(text.as_bytes()))], text, &prov()).unwrap()
    }

    fn theirs(&self, name: &str) -> ChangeInfo {
        let repo = git::Repo::init(&self.dir.path().join(name));
        repo.commit(&[(&format!("{name}.txt"), name)], name);
        self.store.import_git_ref(&repo.path, "refs/heads/main", name, &prov()).unwrap()
    }

    fn state(&self) -> (String, Vec<String>) {
        (self.store.oplog(1).unwrap()[0].id.clone(), self.store.visible_heads().unwrap())
    }

    /// The change's visible commit, `None` once it is abandoned.
    fn current(&self, change: &ChangeInfo) -> Option<String> {
        self.store.change_commits(&change.change_id).unwrap().into_iter().next()
    }
}

fn authorize(store: &Repo, remote: &Path) -> git::Repo {
    let host = git::Repo::init_bare(remote);
    store.authorize_local_remote(remote).unwrap();
    host
}

#[test]
fn a_write_on_an_earlier_version_of_a_change_of_ours_is_superseded_and_publishes_nothing() {
    let env = Env::new(BackendKind::Git);
    let a = env.write(&env.root(), "a.txt", "a");
    let b = env.write(&env.root(), "b.txt", "b");
    env.store.rebase(&Rev::Change(&a.change_id), &Rev::Commit(&b.commit_id), &prov()).unwrap();
    let before = env.state();

    let new_on_it = env.store.write_change(&Rev::Commit(&a.commit_id), &[("c.txt", Some(b"c"))], "c", &prov());
    assert!(matches!(new_on_it, Err(Error::Superseded(_))), "{new_on_it:?}");
    let moved_onto_it = env.store.rebase(&Rev::Change(&b.change_id), &Rev::Commit(&a.commit_id), &prov());
    assert!(matches!(moved_onto_it, Err(Error::Superseded(_))), "{moved_onto_it:?}");
    assert_eq!(env.state(), before, "nothing published");
    assert_eq!(env.store.change_commits(&a.change_id).unwrap().len(), 1);
}

#[test]
fn a_write_that_rewrites_or_drops_a_commit_another_store_wrote_is_immutable_and_publishes_nothing() {
    let env = Env::new(BackendKind::Git);
    let theirs = env.theirs("theirs");
    let ours = env.write(&theirs.commit_id, "o.txt", "ours");
    let elsewhere = env.write(&env.root(), "e.txt", "elsewhere");
    let before = env.state();

    let moved = env.store.rebase(&Rev::Change(&theirs.change_id), &Rev::Commit(&elsewhere.commit_id), &prov());
    assert!(matches!(moved, Err(Error::Immutable(_))), "{moved:?}");
    let dropped = env.store.abandon(&Rev::Change(&theirs.change_id), &prov());
    assert!(matches!(dropped, Err(Error::Immutable(_))), "{dropped:?}");
    assert_eq!(env.state(), before, "nothing published");

    env.store.rebase(&Rev::Change(&ours.change_id), &Rev::Commit(&env.root()), &prov()).unwrap();
    assert_eq!(env.store.change_commits(&theirs.change_id).unwrap(), vec![theirs.commit_id], "theirs stays");
}

/// A branch this store pushed stays ours to rewrite; once someone else's push puts a commit of ours on a branch, as a
/// host's merge into trunk does, it is not.
#[test]
fn a_commit_of_ours_on_someone_elses_branch_is_immutable_and_one_on_our_published_branch_is_not() {
    let env = Env::new(BackendKind::Git);
    let remote = env.dir.path().join("remote.git");
    let host = authorize(&env.store, &remote);
    let url = remote.to_str().unwrap();
    let published = env.write(&env.root(), "p.txt", "published");
    env.store.push("origin", url, "feature", &Rev::Change(&published.change_id), &[], &prov()).unwrap();
    env.store.fetch("origin", url, &prov()).unwrap();
    env.store.rebase(&Rev::Change(&published.change_id), &Rev::Commit(&env.root()), &prov()).unwrap();

    let landed = env.write(&env.root(), "l.txt", "landed");
    let bridge = git::Repo::open(&env.store.git_dir(), &host);
    bridge.git(&["push", "--quiet", url, &format!("{}:refs/heads/main", landed.commit_id)]);
    env.store.fetch("origin", url, &prov()).unwrap();
    let before = env.state();
    let moved = env.store.rebase(&Rev::Change(&landed.change_id), &Rev::Commit(&published.commit_id), &prov());
    assert!(matches!(moved, Err(Error::Immutable(_))), "{moved:?}");
    assert_eq!(env.state(), before, "nothing published");
}

/// Random writes through every path the publisher serves, some of them naming hidden, foreign or landed commits:
/// after each, every change of ours has at most one visible commit, every earlier version stays hidden, every commit
/// another store wrote stays as it was, and a refused write changed nothing.
/// Another version of a live change of ours, brought by an import, is refused as a bug until the fetch rules land it
/// (never mixed in), and the refused import leaves no keep ref: one the next write placed would keep commits nothing
/// names, for good.
#[test]
fn an_import_of_another_version_of_a_live_change_of_ours_is_refused_and_leaves_no_keep_ref() {
    let env = Env::new(BackendKind::Git);
    let change = env.write(&env.root(), "a.txt", "ours");
    let twin_root = env.dir.path().join("twin");
    copy_tree(env.store.root(), &twin_root);
    let twin = Repo::open(&twin_root, &common::opts(9)).unwrap();
    let under = twin.write_change(&Rev::Commit(&env.root()), &[("b.txt", Some(b"b"))], "under", &prov()).unwrap();
    twin.rebase(&Rev::Change(&change.change_id), &Rev::Commit(&under.commit_id), &prov()).unwrap();
    let other_version = twin.show(&Rev::Change(&change.change_id)).unwrap().commit_id;
    let bundle = env.dir.path().join("twin.bundle");
    twin.bundle_export(&Rev::Commit(&other_version), &[], &bundle).unwrap();
    let before = env.state();

    let err = env.store.bundle_import(&bundle, &prov()).unwrap_err();
    assert!(matches!(err, Error::Bug(_)), "{err}");
    assert_eq!(env.state(), before, "nothing published");
    env.write(&env.root(), "c.txt", "a later write");
    let kept = keep_refs(env.store.root());
    for id in [&other_version, &under.commit_id] {
        assert!(!kept.iter().any(|name| name.ends_with(id.as_str())), "{id} kept: {kept:?}");
    }
}

/// The keep refs in the store's git directory.
fn keep_refs(store: &Path) -> Vec<String> {
    let out = std::process::Command::new("git")
        .args(["--git-dir", &store.join("bridge").display().to_string(), "for-each-ref", "--format=%(refname)"])
        .arg("refs/jj/keep/")
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().lines().map(str::to_string).collect()
}

/// A copy of a directory tree's directories and files, as a person copying a store to another device would make.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().flatten() {
        let (kind, target) = (entry.file_type().unwrap(), to.join(entry.file_name()));
        if kind.is_dir() {
            copy_tree(&entry.path(), &target);
        } else if kind.is_file() {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[test]
fn every_write_keeps_one_visible_commit_per_change_of_ours_and_never_rewrites_theirs() {
    for seed in 0..4 {
        let env = Env::with_seed(BackendKind::Git, seed);
        let mut history = JjHistory::new(env.reopen(), prov());
        let mut random = Random(seed);
        let mut ours: Vec<ChangeInfo> = vec![env.write(&env.root(), "a.txt", "0")];
        let mut theirs: Vec<ChangeInfo> = vec![env.theirs("theirs0")];
        let mut replaced: BTreeSet<String> = BTreeSet::new();
        for step in 0..40 {
            let before = env.state();
            let current: Vec<Option<String>> = ours.iter().map(|c| env.current(c)).collect();
            let live: Vec<&String> = current.iter().flatten().collect();
            let any_commit = |random: &mut Random| -> String {
                match random.below(4) {
                    0 => theirs[random.below(theirs.len())].commit_id.clone(),
                    1 if !replaced.is_empty() => replaced.iter().nth(random.below(replaced.len())).unwrap().clone(),
                    _ if !live.is_empty() => live[random.below(live.len())].clone(),
                    _ => env.root(),
                }
            };
            let change = ours[random.below(ours.len())].clone();
            let what = random.below(6);
            let done: Result<(), Error> = match what {
                0 => {
                    let parent = any_commit(&mut random);
                    let text = format!("{step}");
                    env.store
                        .write_change(&Rev::Commit(&parent), &[("n.txt", Some(text.as_bytes()))], &text, &prov())
                        .map(|written| ours.push(written))
                }
                1 => {
                    let onto = any_commit(&mut random);
                    env.store.rebase(&Rev::Change(&change.change_id), &Rev::Commit(&onto), &prov()).map(drop)
                }
                2 => {
                    let target = theirs[random.below(theirs.len())].clone();
                    env.store.rebase(&Rev::Change(&target.change_id), &Rev::Commit(&env.root()), &prov()).map(drop)
                }
                3 => env.store.abandon(&Rev::Change(&change.change_id), &prov()),
                4 => save(&mut history, &change, step),
                _ => {
                    theirs.push(env.theirs(&format!("theirs{step}")));
                    Ok(())
                }
            };
            match done {
                Ok(()) => {}
                Err(Error::Superseded(_) | Error::Immutable(_) | Error::Refused(_) | Error::NotFound(_)) => {
                    assert_eq!(env.state(), before, "seed {seed} step {step}: a refused write {what} published");
                }
                Err(e) => panic!("seed {seed} step {step}: write {what}: {e}"),
            }
            for (change, was) in ours.iter().zip(&current) {
                let visible = env.store.change_commits(&change.change_id).unwrap();
                assert!(visible.len() <= 1, "seed {seed} step {step}: {visible:?}");
                if let Some(was) = was
                    && visible.first() != Some(was)
                {
                    replaced.insert(was.clone());
                }
            }
            for change in &ours {
                for commit in env.store.change_commits(&change.change_id).unwrap() {
                    assert!(!replaced.contains(&commit), "seed {seed} step {step}: {commit} came back");
                }
            }
            for change in &theirs {
                let visible = env.store.change_commits(&change.change_id).unwrap();
                assert_eq!(visible, vec![change.commit_id.clone()], "seed {seed} step {step}");
            }
        }
    }
}

/// A save of one more file into `change` through the lanes history, as a copy's update makes.
fn save(history: &mut JjHistory, change: &ChangeInfo, step: usize) -> Result<(), Error> {
    let change = ChangeId::new(&from_letters(&change.change_id)).unwrap();
    loop {
        let head = history.head()?;
        let base = match history.change_tree(&head, &change)? {
            ChangeTree::One(tree) => tree,
            ChangeTree::Immutable(_) | ChangeTree::Gone | ChangeTree::Divergent => return Ok(()),
        };
        let file = File::normal(format!("{step}").into_bytes());
        let captured = history.trees_mut().edit(&base, &[(format!("s{step}.txt"), Some(file))])?;
        let carry = Carry { change: change.clone(), base, captured };
        if let Published::Done(_) =
            history.publish(&head, Edit { lanes: head.lanes, carries: vec![carry], backups: vec![] })?
        {
            return Ok(());
        }
    }
}

fn from_letters(letters: &str) -> Vec<u8> {
    let digit = |c: u8| b'z' - c;
    letters.as_bytes().chunks(2).map(|pair| (digit(pair[0]) << 4) | digit(pair[1])).collect()
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
}
