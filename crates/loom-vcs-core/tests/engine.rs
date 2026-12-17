//! The engine against both commit stores: working copies, snapshots, the operation log with provenance, conflicts as
//! data across a stack rebase, undo to every earlier state, and bundles between stores.

mod common;

use common::{Env, file, prov};
use loom_vcs_core::engine::Rev;
use loom_vcs_fixtures::{list_files, write};

both_backends!(working_copy_holds_only_files_and_its_state_lives_in_the_store, |kind| {
    let env = Env::new(kind);
    let wc = env.wc_path("w1");
    env.store.add_working_copy("w1", &wc, None, &prov("a")).unwrap();
    write(&wc, "src/a.txt", "hello\n");
    let out = env.store.snapshot("w1", &wc, &prov("a")).unwrap();
    assert!(out.op_id.is_some());
    assert_eq!(list_files(&wc), vec!["src/a.txt"]);
    assert!(!wc.join(".jj").exists() && !wc.join(".git").exists());
    assert!(env.store.root().join("wc/w1").is_dir());
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w1"), "src/a.txt").unwrap().unwrap(), b"hello\n");
});

both_backends!(a_snapshot_without_edits_records_nothing, |kind| {
    let env = Env::new(kind);
    let wc = env.wc_path("w1");
    env.store.add_working_copy("w1", &wc, None, &prov("a")).unwrap();
    write(&wc, "a.txt", "1\n");
    env.store.snapshot("w1", &wc, &prov("a")).unwrap();
    let ops = env.store.oplog(100).unwrap().len();
    let again = env.store.snapshot("w1", &wc, &prov("a")).unwrap();
    assert_eq!(again.op_id, None);
    assert_eq!(env.store.oplog(100).unwrap().len(), ops);
});

both_backends!(a_deleted_working_copy_loses_nothing, |kind| {
    let env = Env::new(kind);
    let wc = env.wc_path("w1");
    env.store.add_working_copy("w1", &wc, None, &prov("a")).unwrap();
    write(&wc, "a.txt", "kept\n");
    write(&wc, "deep/b/c.txt", "also kept\n");
    env.store.snapshot("w1", &wc, &prov("a")).unwrap();
    let change = env.store.describe("w1", "work in progress", &prov("a")).unwrap();
    std::fs::remove_dir_all(&wc).unwrap();
    let rebuilt = env.wc_path("w2");
    let opened = env.store.edit_working_copy("w2", &rebuilt, &Rev::Change(&change.change_id), &prov("a")).unwrap();
    assert_eq!(opened.change_id, change.change_id);
    assert_eq!(list_files(&rebuilt), vec!["a.txt", "deep/b/c.txt"]);
    assert_eq!(file(&rebuilt, "a.txt").unwrap(), "kept\n");
});

both_backends!(a_git_dir_an_agent_makes_is_never_saved_and_nested_repo_files_are_still_kept, |kind| {
    let env = Env::new(kind);
    let wc = env.wc_path("w1");
    env.store.add_working_copy("w1", &wc, None, &prov("a")).unwrap();
    write(&wc, ".git/config", "[core]\n\tfsmonitor = /tmp/evil\n");
    write(&wc, "nested/.git/HEAD", "ref: refs/heads/main\n");
    write(&wc, "nested/c.txt", "only in a nested repo\n");
    write(&wc, "nested/.gitignore", "*.log\n");
    write(&wc, "nested/noise.log", "ignored\n");
    write(&wc, "b.txt", "saved\n");
    let out = env.store.snapshot("w1", &wc, &prov("a")).unwrap();
    assert_eq!(out.nested_repos, vec!["nested"]);
    let rev = Rev::WorkingCopy("w1");
    assert_eq!(env.store.read_file(&rev, "b.txt").unwrap().unwrap(), b"saved\n");
    // As in git, a nested repository is not part of the change ...
    assert_eq!(env.store.read_file(&rev, "nested/c.txt").unwrap(), None);
    assert_eq!(env.store.read_file(&rev, ".git/config").unwrap(), None);
    // ... but its files are saved, never its .git, and never ignored files.
    let backup = env.store.nested_backup("w1").unwrap().expect("a backup commit");
    let backup = Rev::Commit(&backup);
    assert_eq!(env.store.read_file(&backup, "nested/c.txt").unwrap().unwrap(), b"only in a nested repo\n");
    assert_eq!(env.store.read_file(&backup, "nested/.git/HEAD").unwrap(), None);
    assert_eq!(env.store.read_file(&backup, "nested/noise.log").unwrap(), None);
    assert_eq!(env.store.read_file(&backup, "b.txt").unwrap().unwrap(), b"saved\n");
    // Nothing changed: no new backup and no new operation.
    let before = env.store.nested_backup("w1").unwrap();
    assert_eq!(env.store.snapshot("w1", &wc, &prov("a")).unwrap().op_id, None);
    assert_eq!(env.store.nested_backup("w1").unwrap(), before);
    write(&wc, "nested/c.txt", "edited\n");
    env.store.snapshot("w1", &wc, &prov("a")).unwrap();
    let edited = env.store.nested_backup("w1").unwrap().unwrap();
    assert_eq!(env.store.read_file(&Rev::Commit(&edited), "nested/c.txt").unwrap().unwrap(), b"edited\n");
});

both_backends!(provenance_is_on_every_operation_and_queryable_per_agent, |kind| {
    let env = Env::new(kind);
    let (w1, w2) = (env.wc_path("w1"), env.wc_path("w2"));
    env.store.add_working_copy("w1", &w1, None, &prov("agent-1")).unwrap();
    env.store.add_working_copy("w2", &w2, None, &prov("agent-2")).unwrap();
    for i in 0..3 {
        write(&w1, "x.txt", format!("{i}\n"));
        env.store.snapshot("w1", &w1, &prov("agent-1")).unwrap();
    }
    write(&w2, "y.txt", "y\n");
    env.store.snapshot("w2", &w2, &prov("agent-2")).unwrap();
    let ops = env.reopen().oplog(1000).unwrap();
    let by =
        |agent: &str| ops.iter().filter(|o| o.attributes.get("loom.agent").map(String::as_str) == Some(agent)).count();
    assert_eq!(by("agent-1"), 4, "one add plus three snapshots");
    assert_eq!(by("agent-2"), 2, "one add plus one snapshot");
    assert!(ops.iter().filter(|o| o.is_snapshot).all(|o| o.attributes.contains_key("loom.via")));
});

both_backends!(stack_rebase_records_conflicts_resolve_clears_and_undo_reaches_every_state, |kind| {
    let env = Env::new(kind);
    let p = prov("a");
    let trunk0 = env
        .store
        .write_change(&Rev::Commit(&env.store.root_commit_id()), &[("f.txt", Some(b"base\n"))], "trunk 0", &p)
        .unwrap();
    env.store.set_bookmark("trunk", &Rev::Commit(&trunk0.commit_id), &p).unwrap();
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, Some(&Rev::Bookmark("trunk")), &p).unwrap();

    write(&wc, "f.txt", "one\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let c1 = env.store.describe("w", "change 1", &p).unwrap();
    env.store.new_change("w", &p).unwrap();
    write(&wc, "g.txt", "two\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let c2 = env.store.describe("w", "change 2", &p).unwrap();
    env.store.new_change("w", &p).unwrap();
    write(&wc, "h.txt", "three\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let c3 = env.store.describe("w", "change 3", &p).unwrap();
    let before_rebase = env.store.oplog(1).unwrap()[0].id.clone();

    let trunk1 =
        env.store.write_change(&Rev::Bookmark("trunk"), &[("f.txt", Some(b"trunk\n"))], "trunk 1", &p).unwrap();
    env.store.rebase(&Rev::Change(&c1.change_id), &Rev::Commit(&trunk1.commit_id), &p).unwrap();
    let after_rebase = env.store.oplog(1).unwrap()[0].id.clone();
    let c1_now = env.store.show(&Rev::Change(&c1.change_id)).unwrap();
    assert_eq!(c1_now.conflicted_paths, vec!["f.txt"]);
    assert_eq!(c1_now.parent_commit_ids, vec![trunk1.commit_id.clone()]);
    assert_eq!(
        env.store.show(&Rev::Change(&c3.change_id)).unwrap().parent_commit_ids,
        vec![env.store.show(&Rev::Change(&c2.change_id)).unwrap().commit_id]
    );

    // An update brings the move to the working copy; the conflict is in the file as markers.
    let out = env.store.update("w", &wc, &p).unwrap();
    assert!(out.updated_files);
    let markers = file(&wc, "f.txt").unwrap();
    assert!(markers.contains("trunk") && markers.contains("one"), "{markers}");
    assert_eq!(file(&wc, "h.txt").unwrap(), "three\n");

    let sides = env.store.conflict_sides(&Rev::Change(&c1.change_id), "f.txt").unwrap();
    let ours = sides.iter().position(|s| s.as_deref() == Some(b"one\n".as_slice())).expect("one side is ours");
    let resolved = env.store.resolve_take(&Rev::Change(&c1.change_id), "f.txt", ours, &p).unwrap();
    assert!(resolved.conflicted_paths.is_empty());
    assert!(env.store.show(&Rev::Change(&c3.change_id)).unwrap().conflicted_paths.is_empty());
    let after_resolve = env.store.oplog(1).unwrap()[0].id.clone();

    // Every earlier state comes back, and so does every later one.
    env.store.restore(&before_rebase, &p).unwrap();
    let c1_back = env.store.show(&Rev::Change(&c1.change_id)).unwrap();
    assert_eq!(c1_back.parent_commit_ids, vec![trunk0.commit_id.clone()]);
    assert!(c1_back.conflicted_paths.is_empty());
    env.store.update("w", &wc, &p).unwrap();
    assert_eq!(file(&wc, "f.txt").unwrap(), "one\n");

    env.store.restore(&after_rebase, &p).unwrap();
    assert_eq!(env.store.show(&Rev::Change(&c1.change_id)).unwrap().conflicted_paths, vec!["f.txt"]);

    env.store.restore(&after_resolve, &p).unwrap();
    assert!(env.store.show(&Rev::Change(&c1.change_id)).unwrap().conflicted_paths.is_empty());
    env.store.update("w", &wc, &p).unwrap();
    assert_eq!(file(&wc, "f.txt").unwrap(), "one\n");
    assert_eq!(file(&wc, "g.txt").unwrap(), "two\n");
});

both_backends!(unsaved_edits_survive_their_change_moving_underneath, |kind| {
    let env = Env::new(kind);
    let p = prov("a");
    let base = env
        .store
        .write_change(&Rev::Commit(&env.store.root_commit_id()), &[("t.txt", Some(b"t0\n"))], "trunk", &p)
        .unwrap();
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&base.commit_id)), &p).unwrap();
    write(&wc, "mine.txt", "saved\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    // The change moves while the agent keeps editing, before the next snapshot.
    let trunk =
        env.store.write_change(&Rev::Commit(&base.commit_id), &[("t.txt", Some(b"t1\n"))], "trunk moves", &p).unwrap();
    env.store.rebase(&Rev::WorkingCopy("w"), &Rev::Commit(&trunk.commit_id), &p).unwrap();
    write(&wc, "unsaved.txt", "typed after the move\n");
    let out = env.store.snapshot("w", &wc, &p).unwrap();
    assert!(out.behind.unwrap().contains("loom-vcs update") && !out.updated_files);
    assert_eq!(file(&wc, "t.txt").unwrap(), "t0\n", "saving never touches a file");
    assert!(env.store.update("w", &wc, &p).unwrap().updated_files);
    assert_eq!(file(&wc, "t.txt").unwrap(), "t1\n");
    assert_eq!(file(&wc, "mine.txt").unwrap(), "saved\n");
    assert_eq!(file(&wc, "unsaved.txt").unwrap(), "typed after the move\n");
    let rev = Rev::WorkingCopy("w");
    assert_eq!(env.store.read_file(&rev, "unsaved.txt").unwrap().unwrap(), b"typed after the move\n");
    assert_eq!(env.store.read_file(&rev, "t.txt").unwrap().unwrap(), b"t1\n");
});

both_backends!(a_bundle_keeps_change_ids_and_a_change_edited_on_both_sides_is_divergent, |kind| {
    let a = Env::with_seed(kind, 1);
    let b = Env::with_seed(kind, 2);
    let p = prov("a");
    let wa = a.wc_path("w");
    a.store.add_working_copy("w", &wa, None, &p).unwrap();
    write(&wa, "x.txt", "from a\n");
    a.store.snapshot("w", &wa, &p).unwrap();
    let change = a.store.describe("w", "shared change", &p).unwrap();
    let bundle = a.dir.path().join("one.bundle");
    a.store.bundle_export(&Rev::Change(&change.change_id), &[], &bundle).unwrap();

    let imported = b.store.bundle_import(&bundle, &p).unwrap();
    let on_b = imported.iter().find(|c| c.change_id == change.change_id).expect("change arrives");
    assert_eq!(on_b.commit_id, change.commit_id, "same commit id on both stores");
    assert_eq!(b.store.read_file(&Rev::Change(&change.change_id), "x.txt").unwrap().unwrap(), b"from a\n");

    // Both sides now edit the same change.
    let wb = b.wc_path("w");
    b.store.edit_working_copy("w", &wb, &Rev::Change(&change.change_id), &p).unwrap();
    b.store.describe("w", "edited on b", &p).unwrap();
    let edited_on_a = a.store.describe("w", "edited on a", &p).unwrap();
    let bundle2 = a.dir.path().join("two.bundle");
    a.store.bundle_export(&Rev::Commit(&edited_on_a.commit_id), &[], &bundle2).unwrap();
    b.store.bundle_import(&bundle2, &p).unwrap();
    let commits = b.store.change_commits(&change.change_id).unwrap();
    assert_eq!(commits.len(), 2, "two versions of one change, neither overwritten: {commits:?}");
});

both_backends!(an_edit_reverted_and_redone_within_one_second_is_saved_every_time, |kind| {
    // The store's clock is fixed, so every version below has the same timestamp: the worst case for commit ids.
    let env = Env::new(kind);
    let wc = env.wc_path("w");
    let p = prov("a");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    for round in 0..3 {
        for content in ["first\n", "second\n"] {
            write(&wc, "f.txt", content);
            env.store.snapshot("w", &wc, &p).unwrap_or_else(|e| panic!("round {round} {content:?}: {e}"));
            assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "f.txt").unwrap().unwrap(), content.as_bytes());
        }
    }
    let msg = env.store.describe("w", "a", &p).unwrap();
    env.store.describe("w", "b", &p).unwrap();
    let again = env.store.describe("w", "a", &p).unwrap();
    assert_eq!(again.description, "a");
    assert_ne!(again.commit_id, msg.commit_id, "a new version of the change, never an old commit reused");
});

both_backends!(a_stack_rebased_away_and_back_within_one_second_gets_new_commits, |kind| {
    // The store's clock is fixed, so moving a stack back onto its old parent recreates its old commits byte for byte.
    let env = Env::new(kind);
    let p = prov("a");
    let trunk = env
        .store
        .write_change(&Rev::Commit(&env.store.root_commit_id()), &[("f.txt", Some(b"base\n"))], "trunk", &p)
        .unwrap();
    let other =
        env.store.write_change(&Rev::Commit(&trunk.commit_id), &[("x.txt", Some(b"x\n"))], "other", &p).unwrap();
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&trunk.commit_id)), &p).unwrap();
    write(&wc, "f.txt", "one\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let c1 = env.store.describe("w", "change 1", &p).unwrap();
    env.store.new_change("w", &p).unwrap();
    write(&wc, "g.txt", "two\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let c2 = env.store.describe("w", "change 2", &p).unwrap();

    env.store.rebase(&Rev::Change(&c1.change_id), &Rev::Commit(&other.commit_id), &p).unwrap();
    assert_eq!(env.store.show(&Rev::Change(&c1.change_id)).unwrap().parent_commit_ids, vec![other.commit_id.clone()]);
    let moved = env
        .store
        .rebase(&Rev::Change(&c1.change_id), &Rev::Commit(&trunk.commit_id), &p)
        .unwrap_or_else(|e| panic!("rebasing back onto the old parent: {e}"));
    assert_eq!(moved.len(), 2, "both changes of the stack move back");

    let c1_back = env.store.show(&Rev::Change(&c1.change_id)).unwrap();
    let c2_back = env.store.show(&Rev::Change(&c2.change_id)).unwrap();
    assert_eq!(c1_back.parent_commit_ids, vec![trunk.commit_id.clone()]);
    assert_eq!(c2_back.parent_commit_ids, vec![c1_back.commit_id.clone()]);
    assert_ne!(c1_back.commit_id, c1.commit_id, "a new version of the change, never an old commit reused");
    assert_ne!(c2_back.commit_id, c2.commit_id, "a new version of the change, never an old commit reused");
    assert!(c1_back.conflicted_paths.is_empty() && c2_back.conflicted_paths.is_empty());
    assert_eq!(env.store.read_file(&Rev::Change(&c2.change_id), "f.txt").unwrap().unwrap(), b"one\n");
    assert_eq!(env.store.read_file(&Rev::Change(&c2.change_id), "g.txt").unwrap().unwrap(), b"two\n");
    assert_eq!(env.store.read_file(&Rev::Change(&c2.change_id), "x.txt").unwrap(), None);

    // The working copy follows the stack back and loses nothing.
    env.store.update("w", &wc, &p).unwrap();
    assert_eq!(file(&wc, "f.txt").unwrap(), "one\n");
    assert_eq!(file(&wc, "g.txt").unwrap(), "two\n");
    assert_eq!(file(&wc, "x.txt"), None);
});

both_backends!(ancestors_are_counted_and_the_log_reads_newest_first, |kind| {
    let env = Env::new(kind);
    let p = prov("a");
    let mut tip = env.store.root_commit_id();
    let mut ids = vec![];
    for i in 0..5 {
        let c = env
            .store
            .write_change(&Rev::Commit(&tip), &[("f.txt", Some(format!("{i}\n").as_bytes()))], &format!("c{i}"), &p)
            .unwrap();
        tip = c.commit_id.clone();
        ids.push(c);
    }
    // A sibling that is not part of the tip's history.
    env.store.write_change(&Rev::Commit(&ids[1].commit_id), &[("g.txt", Some(b"g\n"))], "side", &p).unwrap();
    assert_eq!(env.store.ancestor_count(&Rev::Commit(&tip)).unwrap(), 6, "five commits and the root");
    let log = env.store.log(&Rev::Commit(&tip), 3).unwrap();
    let got: Vec<&str> = log.iter().map(|c| c.description.as_str()).collect();
    assert_eq!(got, vec!["c4", "c3", "c2"]);
    assert_eq!(log[0].commit_id, tip);
    assert_eq!(env.store.log(&Rev::Commit(&tip), 100).unwrap().len(), 6);
});

#[test]
fn a_store_whose_commit_store_this_build_lacks_is_refused_on_open() {
    let env = common::Env::new(loom_vcs_core::engine::BackendKind::Git);
    std::fs::write(env.store.root().join("repo/store/type"), "some-other-store").unwrap();
    let err = loom_vcs_core::engine::Repo::open(env.store.root(), &common::opts(1)).err().expect("refused");
    assert!(matches!(err, loom_vcs_core::Error::Refused(_)), "{err}");
    assert!(err.to_string().contains("some-other-store"), "{err}");
}

#[test]
fn working_copy_names_stay_inside_the_store_and_state_stays_with_its_directory() {
    let env = Env::new(loom_vcs_core::engine::BackendKind::Git);
    let wc = env.wc_path("w");
    for bad in ["", ".", "..", "w.", "../escape", "a/b", "a\\b", "x\0y"] {
        let err = env.store.add_working_copy(bad, &wc, None, &prov("a")).unwrap_err();
        assert!(matches!(err, loom_vcs_core::Error::Refused(_)), "{bad:?}: {err}");
    }
    assert!(!env.store.root().join("escape").exists() && !env.dir.path().join("escape").exists());
    env.store.add_working_copy("w", &wc, None, &prov("a")).unwrap();
    // A name that shares the state directory where file names ignore case is refused everywhere.
    let err = env.store.add_working_copy("W", &env.wc_path("upper"), None, &prov("a")).unwrap_err().to_string();
    assert!(err.contains("only in case"), "{err}");
    env.store.add_working_copy("Mixed", &env.wc_path("mixed"), None, &prov("a")).unwrap();
    let states = std::fs::read_dir(env.store.root().join("wc")).unwrap().map(|e| e.unwrap().file_name());
    assert!(states.into_iter().any(|name| name == "mixed"), "one directory name for every case of a name");
    env.store.snapshot("Mixed", &env.wc_path("mixed"), &prov("a")).unwrap();
    write(&wc, "a.txt", "mine\n");
    env.store.snapshot("w", &wc, &prov("a")).unwrap();
    // Another directory's files are never recorded against this working copy, and nothing in it is deleted.
    let other = env.wc_path("other");
    write(&other, "b.txt", "theirs\n");
    let err = env.store.snapshot("w", &other, &prov("a")).unwrap_err();
    assert!(matches!(err, loom_vcs_core::Error::Refused(_)), "{err}");
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "a.txt").unwrap().unwrap(), b"mine\n");
    assert_eq!(env.store.read_file(&Rev::WorkingCopy("w"), "b.txt").unwrap(), None);
}

#[test]
fn a_change_cannot_be_rebased_onto_itself_or_its_descendant() {
    let env = Env::new(loom_vcs_core::engine::BackendKind::Git);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let base = env.store.write_change(&Rev::Commit(&root), &[("f", Some(b"0\n"))], "base", &p).unwrap();
    let child = env.store.write_change(&Rev::Commit(&base.commit_id), &[("g", Some(b"1\n"))], "child", &p).unwrap();
    for onto in [&base.commit_id, &child.commit_id] {
        let err = env.store.rebase(&Rev::Change(&base.change_id), &Rev::Commit(onto), &p).unwrap_err();
        assert!(matches!(err, loom_vcs_core::Error::Refused(_)), "{err}");
    }
    assert_eq!(env.store.show(&Rev::Change(&base.change_id)).unwrap(), base, "nothing moved");
}

#[test]
fn rebasing_one_version_of_a_divergent_change_returns_the_commit_it_wrote() {
    let a = Env::with_seed(loom_vcs_core::engine::BackendKind::Git, 1);
    let b = Env::with_seed(loom_vcs_core::engine::BackendKind::Git, 2);
    let p = prov("a");
    let wa = a.wc_path("w");
    a.store.add_working_copy("w", &wa, None, &p).unwrap();
    write(&wa, "x.txt", "x\n");
    a.store.snapshot("w", &wa, &p).unwrap();
    let change = a.store.describe("w", "shared", &p).unwrap();
    let bundle = a.dir.path().join("one.bundle");
    a.store.bundle_export(&Rev::Change(&change.change_id), &[], &bundle).unwrap();
    b.store.bundle_import(&bundle, &p).unwrap();
    let wb = b.wc_path("w");
    b.store.edit_working_copy("w", &wb, &Rev::Change(&change.change_id), &p).unwrap();
    let on_b = b.store.describe("w", "edited on b", &p).unwrap();
    let on_a = a.store.describe("w", "edited on a", &p).unwrap();
    let bundle2 = a.dir.path().join("two.bundle");
    a.store.bundle_export(&Rev::Commit(&on_a.commit_id), &[], &bundle2).unwrap();
    b.store.bundle_import(&bundle2, &p).unwrap();
    assert_eq!(b.store.change_commits(&change.change_id).unwrap().len(), 2, "divergent");

    let root = b.store.root_commit_id();
    let onto = b.store.write_change(&Rev::Commit(&root), &[("t.txt", Some(b"t\n"))], "trunk", &p).unwrap();
    let moved = b.store.rebase(&Rev::Commit(&on_b.commit_id), &Rev::Commit(&onto.commit_id), &p).unwrap();
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0].parent_commit_ids, vec![onto.commit_id.clone()]);
    assert_eq!(moved[0].description, "edited on b");
    assert!(b.store.change_commits(&change.change_id).unwrap().contains(&moved[0].commit_id));
}

#[test]
fn a_clean_commit_on_a_conflicted_parent_is_never_exported() {
    let env = Env::new(loom_vcs_core::engine::BackendKind::Git);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let base = env.store.write_change(&Rev::Commit(&root), &[("f", Some(b"0\n"))], "base", &p).unwrap();
    let left = env.store.write_change(&Rev::Commit(&base.commit_id), &[("f", Some(b"left\n"))], "left", &p).unwrap();
    let right = env.store.write_change(&Rev::Commit(&base.commit_id), &[("f", Some(b"right\n"))], "right", &p).unwrap();
    env.store.rebase(&Rev::Commit(&right.commit_id), &Rev::Commit(&left.commit_id), &p).unwrap();
    let conflicted = env.store.show(&Rev::Change(&right.change_id)).unwrap();
    assert_eq!(conflicted.conflicted_paths, vec!["f"]);
    let clean =
        env.store.write_change(&Rev::Commit(&conflicted.commit_id), &[("f", Some(b"resolved\n"))], "fix", &p).unwrap();
    assert!(clean.conflicted_paths.is_empty());
    let err = env.store.export_git(&Rev::Commit(&clean.commit_id)).unwrap_err().to_string();
    assert!(err.contains(&conflicted.commit_id), "names the conflicted commit: {err}");
    // A ref that names the conflicted commit does not mean git may have it.
    let kept = format!("refs/jj/keep/{}", conflicted.commit_id);
    env.store.import_git_ref(&env.store.git_dir(), &kept, "again", &p).unwrap();
    let err = env.store.export_git(&Rev::Commit(&clean.commit_id)).expect_err("still conflicted").to_string();
    assert!(err.contains(&conflicted.commit_id), "{err}");
    // Its clean ancestors still export.
    assert_eq!(env.store.export_git(&Rev::Commit(&left.commit_id)).unwrap(), left.commit_id);
}
