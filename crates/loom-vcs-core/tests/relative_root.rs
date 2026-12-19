//! A store named by a path relative to the working directory. Its own test binary: it changes the process's working
//! directory, which no other test may share.

mod common;

use std::path::Path;

use common::{opts, prov};
use loom_vcs_core::engine::{BackendKind, Repo, Rev};

#[test]
fn a_store_created_and_reopened_through_a_relative_path_works() {
    let dir = loom_vcs_fixtures::scratch();
    std::env::set_current_dir(dir.path()).unwrap();
    let store = Repo::init(Path::new("store"), BackendKind::Git, &opts(7)).unwrap();
    let root = store.root_commit_id();
    let c = store.write_change(&Rev::Commit(&root), &[("f.txt", Some(b"x\n"))], "first", &prov("a")).unwrap();
    drop(store);
    let reopened = Repo::open(Path::new("store"), &opts(7)).unwrap();
    assert_eq!(reopened.read_file(&Rev::Commit(&c.commit_id), "f.txt").unwrap().unwrap(), b"x\n");
}
