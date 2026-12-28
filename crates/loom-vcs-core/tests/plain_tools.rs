//! Plain tools beside a store. jj refuses it, so it never writes an operation head beside `HEAD`. Git reads the
//! bridge. A person's clone the store imported from is only read and its objects are copied, so their own `git gc`
//! there loses nothing of the store's.

mod common;

use common::{Env, prov};
use jj_lib::config::StackedConfig;
use jj_lib::default_backend_factories::{default_backend_factories, default_workspace_loader_factory};
use jj_lib::settings::UserSettings;
use jj_lib::store_factories::StoreLoadError;
use jj_lib::workspace::WorkspaceLoadError;
use loom_vcs_core::engine::{BackendKind, FsckDepth, Repo, Rev};
use loom_vcs_fixtures::git;

/// A store with a change of its own and a conflicted one, so the bridge holds a conflict too. Returns both changes.
fn store(env: &Env) -> (String, String) {
    let p = prov("plain");
    let root = env.store.root_commit_id();
    let base = env.store.write_change(&Rev::Commit(&root), &[("f", Some(b"base\n"))], "base", &p).unwrap();
    let mine = env.store.write_change(&Rev::Commit(&base.commit_id), &[("f", Some(b"mine\n"))], "mine", &p).unwrap();
    let theirs =
        env.store.write_change(&Rev::Commit(&base.commit_id), &[("f", Some(b"theirs\n"))], "theirs", &p).unwrap();
    let rebased = env.store.rebase(&Rev::Change(&mine.change_id), &Rev::Commit(&theirs.commit_id), &p).unwrap();
    assert!(rebased.iter().any(|change| !change.conflicted_paths.is_empty()), "the rebase made a conflict");
    (base.change_id, mine.change_id)
}

#[test]
fn plain_jj_finds_no_workspace_and_refuses_the_operation_heads_it_does_not_know() {
    let env = Env::new(BackendKind::Git);
    store(&env);
    let root = env.store.root();
    assert!(!root.join(".jj").exists(), "a store is no jj workspace");
    let found = default_workspace_loader_factory().create(root);
    assert!(matches!(found, Err(WorkspaceLoadError::NoWorkspaceHere(_))), "{:?}", found.err());

    let settings = UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    match default_backend_factories().load_repo(&settings, &root.join("repo")) {
        Err(StoreLoadError::UnsupportedType { store, store_type }) => {
            assert_eq!((store, store_type.as_str()), ("operation heads", "loom-vcs"))
        }
        other => panic!("plain jj loaded the store's repository: {:?}", other.err()),
    }
}

#[test]
fn plain_git_reads_the_bridge() {
    let env = Env::new(BackendKind::Git);
    let (base, _) = store(&env);
    let person = git::Repo::init(&env.dir.path().join("person"));
    let bridge = git::Repo::open(&env.store.git_dir(), &person);
    let exported = env.store.export_git(&Rev::Change(&base)).unwrap();
    assert_eq!(bridge.out(&["log", "--format=%s", "-1", &exported]), "base");
    bridge.git(&["fsck", "--no-progress", "--strict"]);
}

#[test]
fn a_persons_git_gc_in_the_clone_the_store_imported_from_leaves_the_store_whole() {
    let env = Env::new(BackendKind::Git);
    let p = prov("plain");
    let clone = git::Repo::init(&env.dir.path().join("clone"));
    clone.commit(&[("a.txt", "first\n")], "first");
    let tip = clone.commit(&[("a.txt", "second\n"), ("b.txt", "b\n")], "second");
    let imported = env.store.import_git_ref(&clone.path, "refs/heads/main", "main", &p).unwrap();
    assert_eq!(imported.commit_id, tip);
    let (base, mine) = store(&env);

    clone.git(&["checkout", "--quiet", "--orphan", "elsewhere"]);
    clone.git(&["rm", "--quiet", "-r", "--cached", "."]);
    clone.git(&["branch", "--quiet", "-D", "main"]);
    clone.git(&["reflog", "expire", "--expire=now", "--all"]);
    clone.git(&["gc", "--quiet", "--prune=now"]);
    let gone = clone.command().args(["cat-file", "-e", &tip]).output().unwrap();
    assert!(!gone.status.success(), "the clone dropped the commit the store imported");

    let store = Repo::open(env.store.root(), &common::opts(1)).unwrap();
    let report = store.fsck(FsckDepth::Full).unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(store.read_file(&Rev::Commit(&tip), "b.txt").unwrap().as_deref(), Some(&b"b\n"[..]));
    assert_eq!(store.read_file(&Rev::Change(&base), "f").unwrap().as_deref(), Some(&b"base\n"[..]));
    let mut sides = store.conflict_sides(&Rev::Change(&mine), "f").unwrap();
    sides.sort();
    assert_eq!(sides, [Some(b"mine\n".to_vec()), Some(b"theirs\n".to_vec())], "the conflict's sides read");
}
