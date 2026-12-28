//! Plain tools beside a store. jj refuses the store itself, so it never writes an operation head beside `HEAD`. Git
//! reads the bridge, and jj attached to the bridge or plain git writing there leaves the store's own refs and data
//! whole. A person's clone the store imported from is only read and its objects are copied, so their own `git gc`
//! there loses nothing of the store's.
//!
//! The jj here is jj-lib at the version this crate pins, not a jj a person may have installed.

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use common::{Env, prov};
use jj_lib::config::StackedConfig;
use jj_lib::default_backend_factories::{default_backend_factories, default_workspace_loader_factory};
use jj_lib::git::GitImportOptions;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::{RefName, WorkspaceName};
use jj_lib::repo::Repo as _;
use jj_lib::settings::UserSettings;
use jj_lib::store_factories::StoreLoadError;
use jj_lib::workspace::{Workspace, WorkspaceLoadError};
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

/// The store's own refs, each with its target.
fn own_refs(bridge: &git::Repo, prefix: &str) -> BTreeSet<String> {
    bridge.out(&["for-each-ref", "--format=%(refname) %(objectname)", prefix]).lines().map(str::to_string).collect()
}

/// The store whole: fsck finds nothing, and a file of a change and both sides of a conflict read.
fn assert_whole(env: &Env, base: &str, mine: &str) {
    let store = Repo::open(env.store.root(), &common::opts(1)).unwrap();
    let report = store.fsck(FsckDepth::Full).unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
    assert_eq!(store.read_file(&Rev::Change(base), "f").unwrap().as_deref(), Some(&b"base\n"[..]));
    let mut sides = store.conflict_sides(&Rev::Change(mine), "f").unwrap();
    sides.sort();
    assert_eq!(sides, [Some(b"mine\n".to_vec()), Some(b"theirs\n".to_vec())], "the conflict's sides read");
}

/// Every file under `dir`, with its bytes.
fn files_under(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(at) = dirs.pop() {
        for entry in std::fs::read_dir(&at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                files.insert(path.strip_prefix(dir).unwrap().to_path_buf(), std::fs::read(&path).unwrap());
            }
        }
    }
    files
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

/// jj attached to the bridge, as `jj git init --git-repo` attaches it, imports the refs there, writes a commit and
/// exports a bookmark for it. The store's own refs keep their targets, and the store stays whole.
#[test]
fn jj_attached_to_the_bridge_writes_beside_the_store_and_leaves_it_whole() {
    let env = Env::new(BackendKind::Git);
    let (base, mine) = store(&env);
    let person = git::Repo::init(&env.dir.path().join("person"));
    let bridge = git::Repo::open(&env.store.git_dir(), &person);
    let (loom_refs, keep_refs) = (own_refs(&bridge, "refs/loom-vcs"), own_refs(&bridge, "refs/jj/keep"));

    let settings = UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    let workspace = env.dir.path().join("jj");
    std::fs::create_dir(&workspace).unwrap();
    let git_dir = env.store.git_dir();
    let attached = Workspace::init_external_git(&settings, &workspace, WorkspaceName::DEFAULT, &git_dir);
    let (_, repo) = pollster::block_on(attached).unwrap();
    let mut tx = repo.start_transaction();
    let options = GitImportOptions {
        abandon_unreachable_commits: false,
        record_synthetic_predecessors: false,
        remote_auto_track_bookmarks: HashMap::new(),
    };
    pollster::block_on(jj_lib::git::import_refs(tx.repo_mut(), &options)).unwrap();
    let root = pollster::block_on(repo.store().root_commit());
    let commit = tx.repo_mut().new_commit(vec![root.id().clone()], root.tree()).set_description("made by jj");
    let made = pollster::block_on(commit.write()).unwrap();
    tx.repo_mut().set_local_bookmark_target(RefName::new("jj-made"), RefTarget::normal(Some(made.id().clone())));
    jj_lib::git::export_refs(tx.repo_mut()).unwrap();
    pollster::block_on(tx.commit("attached")).unwrap();

    assert_eq!(bridge.out(&["rev-parse", "refs/heads/jj-made"]), made.id().hex());
    assert_eq!(own_refs(&bridge, "refs/loom-vcs"), loom_refs, "the store's refs keep their targets");
    let keep_now = own_refs(&bridge, "refs/jj/keep");
    assert!(keep_now.is_superset(&keep_refs), "a keep ref of the store's moved or went: {keep_refs:?} {keep_now:?}");
    assert_whole(&env, &base, &mine);
}

/// Plain git writing to the bridge: a person makes a branch at a commit the store exported, commits on it, moves it,
/// and deletes it. The store keeps none of its state in branches, so it ignores them; its own refs keep their targets
/// and it stays whole.
#[test]
fn plain_git_writing_to_the_bridge_leaves_the_store_whole() {
    let env = Env::new(BackendKind::Git);
    let (base, mine) = store(&env);
    let person = git::Repo::init(&env.dir.path().join("person"));
    let bridge = git::Repo::open(&env.store.git_dir(), &person);
    let (loom_refs, keep_refs) = (own_refs(&bridge, "refs/loom-vcs"), own_refs(&bridge, "refs/jj/keep"));
    let exported = env.store.export_git(&Rev::Change(&base)).unwrap();

    bridge.git(&["update-ref", "refs/heads/person", &exported]);
    let tree = bridge.out(&["rev-parse", &format!("{exported}^{{tree}}")]);
    let theirs = bridge.out(&["commit-tree", &tree, "-p", &exported, "-m", "made by plain git"]);
    bridge.git(&["update-ref", "refs/heads/person", &theirs, &exported]);
    bridge.git(&["branch", "--quiet", "-D", "person"]);

    assert_eq!(own_refs(&bridge, "refs/loom-vcs"), loom_refs, "the store's refs keep their targets");
    assert_eq!(own_refs(&bridge, "refs/jj/keep"), keep_refs, "the store's keep refs keep their targets");
    assert_whole(&env, &base, &mine);
}

/// Importing from a person's clone only reads it: its git directory holds the same files, byte for byte, after.
#[test]
fn an_import_leaves_the_clone_it_reads_byte_for_byte_as_it_was() {
    let env = Env::new(BackendKind::Git);
    let clone = git::Repo::init(&env.dir.path().join("clone"));
    let tip = clone.commit(&[("a.txt", "first\n")], "first");
    let git_dir = clone.path.join(".git");
    let before = files_under(&git_dir);
    let imported = env.store.import_git_ref(&clone.path, "refs/heads/main", "main", &prov("plain")).unwrap();
    assert_eq!(imported.commit_id, tip);
    assert!(files_under(&git_dir) == before, "the import wrote into the clone's git directory");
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
