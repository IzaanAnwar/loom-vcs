//! The git-backend store in full: commit provenance from the operation context, the consistency check, bounded keep
//! refs folded into an archive chain, archive commits for closed working copies, recovery and maintenance.

mod common;

use common::{Env, file, opts, prov};
use loom_vcs_core::engine::{ArchiveFile, BackendKind, FsckDepth, KeepPolicy, Repo, Rev, StoreOptions};
use loom_vcs_fixtures::write;

fn env_with(keep: KeepPolicy) -> Env {
    let dir = loom_vcs_fixtures::scratch();
    let store = Repo::init(&dir.path().join("store"), BackendKind::Git, &StoreOptions { keep, ..opts(7) }).unwrap();
    Env { dir, store }
}

fn assert_consistent(store: &Repo) {
    let report = store.fsck(FsckDepth::Full).unwrap();
    assert!(report.problems.is_empty(), "{:?}", report.problems);
}

#[test]
fn every_commit_records_who_wrote_it_including_commits_restacked_by_someone_else() {
    let env = Env::new(BackendKind::Git);
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &prov("agent-1")).unwrap();
    write(&wc, "a.txt", "1\n");
    env.store.snapshot("w", &wc, &prov("agent-1")).unwrap();
    let first = env.store.describe("w", "first", &prov("agent-1")).unwrap();
    env.store.new_change("w", &prov("agent-1")).unwrap();
    write(&wc, "b.txt", "2\n");
    env.store.snapshot("w", &wc, &prov("agent-1")).unwrap();
    let second = env.store.describe("w", "second", &prov("agent-1")).unwrap();
    let agent = |rev: &Rev<'_>| env.reopen().provenance(rev).unwrap().get("loom.agent").cloned();
    assert_eq!(agent(&Rev::Commit(&first.commit_id)).as_deref(), Some("agent-1"));
    assert_eq!(agent(&Rev::Commit(&second.commit_id)).as_deref(), Some("agent-1"));

    // Another actor rewords the bottom change; jj restacks the top one inside the same transaction.
    let trunk = env
        .store
        .write_change(&Rev::Commit(&env.store.root_commit_id()), &[("t.txt", Some(b"t\n"))], "trunk", &prov("agent-2"))
        .unwrap();
    env.store.rebase(&Rev::Change(&first.change_id), &Rev::Commit(&trunk.commit_id), &prov("agent-2")).unwrap();
    let restacked = env.store.show(&Rev::Change(&second.change_id)).unwrap();
    assert_ne!(restacked.commit_id, second.commit_id);
    assert_eq!(agent(&Rev::Commit(&restacked.commit_id)).as_deref(), Some("agent-2"));
    assert_eq!(agent(&Rev::Commit(&second.commit_id)).as_deref(), Some("agent-1"), "old versions keep theirs");
}

#[test]
fn a_commit_imported_from_git_has_no_provenance_of_its_own() {
    let env = Env::new(BackendKind::Git);
    let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
    source.commit(&[("a.txt", "a\n")], "first");
    env.store.import_git_ref(&source.path, "refs/heads/main", "main", &prov("import")).unwrap();
    assert!(env.store.provenance(&Rev::Bookmark("main")).unwrap().is_empty());
}

#[test]
fn a_busy_store_is_consistent_and_its_index_can_be_rebuilt() {
    let env = Env::new(BackendKind::Git);
    let wc = env.wc_path("w");
    let p = prov("a");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    for i in 0..5 {
        write(&wc, "f.txt", format!("{i}\n"));
        env.store.snapshot("w", &wc, &p).unwrap();
    }
    let change = env.store.describe("w", "work", &p).unwrap();
    let report = env.store.fsck(FsckDepth::Sample).unwrap();
    assert!(report.problems.is_empty() && report.commits > 0 && report.operations > 0, "{report:?}");
    assert_consistent(&env.store);
    let report = env.store.fsck(FsckDepth::Reindex).unwrap();
    assert!(report.problems.is_empty(), "{report:?}");
    let reopened = env.reopen();
    assert_eq!(reopened.show(&Rev::Change(&change.change_id)).unwrap(), change, "the rebuilt index finds it");
    assert_eq!(reopened.log(&Rev::Change(&change.change_id), 10).unwrap().len(), 2);
}

#[test]
fn fsck_reports_a_commit_that_git_gc_could_remove() {
    let env = Env::new(BackendKind::Git);
    let c = env
        .store
        .write_change(&Rev::Commit(&env.store.root_commit_id()), &[("f", Some(b"x"))], "c", &prov("a"))
        .unwrap();
    let keep = env.store.git_dir().join("refs/jj/keep").join(&c.commit_id);
    assert!(keep.exists());
    std::fs::remove_file(&keep).unwrap();
    let report = env.store.fsck(FsckDepth::Sample).unwrap();
    assert!(report.problems.iter().any(|p| p.contains(&c.commit_id) && p.contains("git gc")), "{report:?}");
}

#[test]
fn keep_refs_stay_bounded_and_every_commit_stays_reachable() {
    let env = env_with(KeepPolicy { max_keep_refs: 4, check_every: 1 });
    let wc = env.wc_path("w");
    let p = prov("a");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    let mut commits = vec![];
    for i in 0..30 {
        write(&wc, "f.txt", format!("{i}\n"));
        commits.push(env.store.snapshot("w", &wc, &p).unwrap().change.commit_id);
    }
    assert_eq!(env.store.maintenance_error(), None);
    assert!(env.store.keep_ref_count().unwrap() <= 5, "{}", env.store.keep_ref_count().unwrap());
    assert_consistent(&env.store);
    let home = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("home"));
    let bridge = loom_vcs_fixtures::git::Repo::open(&env.store.git_dir(), &home);
    let in_chain = |id: &str| {
        bridge.command().args(["merge-base", "--is-ancestor", id, "refs/loom/kept"]).status().unwrap().success()
    };
    let keep_ref = |id: &str| env.store.git_dir().join("refs/jj/keep").join(id).exists();
    for id in &commits {
        assert!(in_chain(id) || keep_ref(id), "{id} is kept");
    }
    assert!(commits[..20].iter().all(|id| in_chain(id)), "older commits were folded into the chain");
    // Every commit's content is still there.
    assert_eq!(env.store.read_file(&Rev::Commit(&commits[3]), "f.txt").unwrap().unwrap(), b"3\n");
}

#[test]
fn folding_keeps_old_archive_commits_and_needs_no_keep_refs() {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let mut tip = env.store.root_commit_id();
    for round in 0..2 {
        for i in 0..3 {
            let c = env
                .store
                .write_change(&Rev::Commit(&tip), &[("f", Some(format!("{round}{i}").as_bytes()))], "c", &p)
                .unwrap();
            tip = c.commit_id;
        }
        let report = env.store.fold_keep_refs().unwrap();
        assert_eq!(report.folded, 3, "round {round}");
        assert_eq!(report.archive_commits, 1);
        assert_eq!(env.store.keep_ref_count().unwrap(), 0);
        assert_consistent(&env.store);
    }
    assert_eq!(env.store.fold_keep_refs().unwrap().folded, 0, "nothing left to fold");
}

#[test]
fn a_closed_working_copy_is_archived_in_a_hidden_commit_that_undo_and_restore_keep() {
    let env = Env::new(BackendKind::Git);
    let p = prov("closer");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    write(&wc, "src.txt", "tracked\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let heads_before = env.store.visible_heads().unwrap();
    let files = [
        ArchiveFile { path: ".env", bytes: b"SECRET=1\n", executable: false },
        ArchiveFile { path: "logs/run.log", bytes: b"line\n", executable: false },
        ArchiveFile { path: "tools/run.sh", bytes: b"#!/bin/sh\n", executable: true },
    ];
    let first = env.store.write_archive("w", &Rev::WorkingCopy("w"), &files, &p).unwrap();
    let after_first = env.store.oplog(1).unwrap()[0].id.clone();
    assert_eq!(env.store.archive("w").unwrap().as_deref(), Some(first.as_str()));
    assert_eq!(env.store.visible_heads().unwrap(), heads_before, "an archive is never shown as a head");
    let a = Rev::Commit(&first);
    assert_eq!(env.store.read_file(&a, ".env").unwrap().unwrap(), b"SECRET=1\n");
    assert_eq!(env.store.read_file(&a, "logs/run.log").unwrap().unwrap(), b"line\n");
    assert_eq!(env.store.read_file(&a, "src.txt").unwrap(), None, "only the archived files");
    assert_eq!(env.store.provenance(&a).unwrap().get("loom.agent").map(String::as_str), Some("closer"));

    let second = env
        .store
        .write_archive(
            "w",
            &Rev::WorkingCopy("w"),
            &[ArchiveFile { path: "late.txt", bytes: b"l\n", executable: false }],
            &p,
        )
        .unwrap();
    let info = env.store.show(&Rev::Commit(&second)).unwrap();
    assert!(info.parent_commit_ids.contains(&first), "the earlier archive stays reachable: {info:?}");

    env.store.restore(&after_first, &p).unwrap();
    assert_eq!(env.store.archive("w").unwrap().as_deref(), Some(first.as_str()));
    let reopened = env.reopen();
    assert_eq!(reopened.read_file(&Rev::Commit(&second), "late.txt").unwrap().unwrap(), b"l\n");
    assert_consistent(&reopened);
    assert_eq!(file(&wc, "src.txt").as_deref(), Some("tracked\n"), "the working copy is untouched");
}

#[test]
fn recovery_sets_aside_a_torn_provenance_tail_and_stale_locks_but_not_live_ones() {
    let env = Env::new(BackendKind::Git);
    let c = env
        .store
        .write_change(&Rev::Commit(&env.store.root_commit_id()), &[("f", Some(b"x"))], "c", &prov("a"))
        .unwrap();
    let root = env.store.root().to_path_buf();
    {
        use std::io::Write as _;
        let mut log = std::fs::OpenOptions::new().append(true).open(root.join("provenance.log")).unwrap();
        log.write_all(b"LVP1\x40\x00\x00\x00torn").unwrap();
    }
    let git = env.store.git_dir();
    let stale = git.join("refs/jj/keep").join(format!("{}.lock", c.commit_id));
    let live = git.join("refs/loom-live.lock");
    std::fs::write(&stale, "").unwrap();
    std::fs::write(&live, "").unwrap();
    std::fs::File::options().write(true).open(&stale).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();

    let report = env.reopen().recover().unwrap();
    assert_eq!(report.torn_provenance_bytes, 12);
    assert_eq!(report.stale_locks.len(), 1, "{report:?}");
    assert!(!stale.exists() && live.exists());
    assert_eq!(std::fs::read_dir(root.join("torn/locks")).unwrap().count(), 1, "set aside, not deleted");
    assert!(
        std::fs::read_dir(root.join("torn")).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("provenance.log."))
    );
    let store = env.reopen();
    assert_eq!(store.provenance(&Rev::Commit(&c.commit_id)).unwrap().get("loom.agent").map(String::as_str), Some("a"));
    let after = store.write_change(&Rev::Commit(&c.commit_id), &[("g", Some(b"y"))], "d", &prov("b")).unwrap();
    assert_eq!(
        store.provenance(&Rev::Commit(&after.commit_id)).unwrap().get("loom.agent").map(String::as_str),
        Some("b")
    );
}

#[test]
fn maintenance_packs_loose_objects_and_loses_nothing() {
    let env = Env::new(BackendKind::Git);
    let wc = env.wc_path("w");
    let p = prov("a");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    let mut ids = vec![];
    for i in 0..10 {
        write(&wc, &format!("f{i}.txt"), format!("{i}\n"));
        ids.push(env.store.snapshot("w", &wc, &p).unwrap().change.commit_id);
    }
    let loose_before = env.store.stats().unwrap().git_loose_objects;
    env.store.maintain().unwrap();
    let loose_after = env.store.stats().unwrap().git_loose_objects;
    assert!(loose_after < loose_before, "{loose_before} -> {loose_after}");
    assert_consistent(&env.store);
    for (i, id) in ids.iter().enumerate() {
        let name = format!("f{i}.txt");
        assert_eq!(env.store.read_file(&Rev::Commit(id), &name).unwrap().unwrap(), format!("{i}\n").as_bytes());
    }
}

#[test]
fn a_lost_backend_metadata_table_is_rebuilt_from_the_commits() {
    // A power cut can lose jj's newest metadata table file even where its head marker survived; the store must still
    // read every commit, with its change id, from the git commits themselves.
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    write(&wc, "f.txt", "1\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let change = env.store.describe("w", "kept", &p).unwrap();
    let extra = env.store.root().join("repo/store/extra");
    for entry in std::fs::read_dir(&extra).unwrap().flatten() {
        if entry.file_type().unwrap().is_file() && entry.file_name() != "lock" {
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    let store = env.reopen();
    assert!(env.store.root().join("torn/extra-heads").read_dir().unwrap().count() > 0, "set aside, not deleted");
    assert_eq!(store.show(&Rev::Change(&change.change_id)).unwrap(), change);
    write(&wc, "f.txt", "2\n");
    store.snapshot("w", &wc, &p).unwrap();
    assert_eq!(store.read_file(&Rev::WorkingCopy("w"), "f.txt").unwrap().unwrap(), b"2\n");
}

/// The parent file a jj metadata table file names, if any (the header is a little-endian length, then the name).
fn table_parent(file: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(file).unwrap();
    let len = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
    (len > 0).then(|| String::from_utf8(bytes[4..4 + len].to_vec()).unwrap())
}

#[test]
fn a_metadata_table_whose_older_file_was_lost_is_rebuilt_from_the_commits() {
    // A power cut can keep the newest table file of a chain and lose an older one it names.
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let extra = env.store.root().join("repo/store/extra");
    let mut tip = env.store.root_commit_id();
    let mut last = None;
    let mut parent = None;
    for i in 0..20 {
        let c = env.store.write_change(&Rev::Commit(&tip), &[("f", Some(format!("{i}").as_bytes()))], "c", &p).unwrap();
        tip = c.commit_id.clone();
        last = Some(c);
        let heads: Vec<_> = std::fs::read_dir(extra.join("heads")).unwrap().flatten().collect();
        if let [head] = heads.as_slice() {
            parent = table_parent(&extra.join(head.file_name()));
        }
        if parent.is_some() {
            break;
        }
    }
    let parent = parent.expect("a chain of two table files");
    std::fs::remove_file(extra.join(&parent)).unwrap();

    let store = env.reopen();
    assert!(env.store.root().join("torn/extra-heads").read_dir().unwrap().count() > 0, "set aside, not deleted");
    let last = last.unwrap();
    assert_eq!(store.show(&Rev::Change(&last.change_id)).unwrap(), last);
    assert_consistent(&store);
}

#[test]
fn a_full_check_reads_every_object_and_finds_a_damaged_blob() {
    let env = Env::new(BackendKind::Git);
    let content = b"content that will be damaged\n";
    env.store
        .write_change(&Rev::Commit(&env.store.root_commit_id()), &[("f", Some(content))], "c", &prov("a"))
        .unwrap();
    assert_consistent(&env.store);
    let out = std::process::Command::new("git")
        .args(["hash-object", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write as _;
            child.stdin.take().unwrap().write_all(content)?;
            child.wait_with_output()
        })
        .unwrap();
    let blob = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let path = env.store.git_dir().join("objects").join(&blob[..2]).join(&blob[2..]);
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&path, perms).unwrap();
    // Still a file at the object's path, so connectivity alone would pass.
    std::fs::write(&path, b"not a zlib stream").unwrap();
    let report = env.store.fsck(FsckDepth::Full).unwrap();
    assert!(!report.problems.is_empty(), "the damaged blob is found");
}

#[test]
fn reindexing_rebuilds_the_index_before_it_returns() {
    let env = Env::new(BackendKind::Git);
    env.store.write_change(&Rev::Commit(&env.store.root_commit_id()), &[("f", Some(b"x"))], "c", &prov("a")).unwrap();
    let links = env.store.root().join("repo/index/op_links");
    let count = || std::fs::read_dir(&links).unwrap().count();
    assert!(count() > 0);
    let report = env.store.fsck(FsckDepth::Reindex).unwrap();
    assert!(report.problems.is_empty(), "{report:?}");
    assert!(count() > 0, "rebuilt, not left for the next caller");
}

#[test]
fn recovery_folds_a_store_past_its_bound_counting_packed_keep_refs() {
    let env = env_with(KeepPolicy { max_keep_refs: 3, check_every: 1000 });
    let p = prov("a");
    let mut tip = env.store.root_commit_id();
    for i in 0..5 {
        tip = env
            .store
            .write_change(&Rev::Commit(&tip), &[("f", Some(format!("{i}").as_bytes()))], "c", &p)
            .unwrap()
            .commit_id;
    }
    let packed = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(env.store.git_dir())
        .args(["pack-refs", "--all"])
        .status()
        .unwrap();
    assert!(packed.success());
    assert!(env.store.keep_ref_count().unwrap() > 3);
    let opts = StoreOptions { keep: KeepPolicy { max_keep_refs: 3, check_every: 1000 }, ..opts(0) };
    let store = Repo::open(env.store.root(), &opts).unwrap();
    let report = store.recover().unwrap();
    assert!(report.folded > 3, "{report:?}");
    assert_eq!(store.keep_ref_count().unwrap(), 0);
    assert_consistent(&store);
}

#[test]
fn each_process_checks_the_bound_on_its_first_operation() {
    // Short-lived callers never reach `check_every` operations; each one's first operation checks.
    let policy = KeepPolicy { max_keep_refs: 3, check_every: 1000 };
    let env = env_with(policy);
    let p = prov("a");
    let mut tip = env.store.root_commit_id();
    for i in 0..5 {
        tip = env
            .store
            .write_change(&Rev::Commit(&tip), &[("f", Some(format!("{i}").as_bytes()))], "c", &p)
            .unwrap()
            .commit_id;
    }
    assert!(env.store.keep_ref_count().unwrap() > 3);
    let store = Repo::open(env.store.root(), &StoreOptions { keep: policy, ..opts(0) }).unwrap();
    store.write_change(&Rev::Commit(&tip), &[("g", Some(b"y"))], "d", &p).unwrap();
    assert_eq!(store.keep_ref_count().unwrap(), 0, "the next process's first operation folded");
    assert_consistent(&store);
}

#[test]
fn a_recovered_provenance_tail_stays_recognized_after_later_appends() {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let c = env.store.write_change(&Rev::Commit(&env.store.root_commit_id()), &[("f", Some(b"x"))], "c", &p).unwrap();
    let root = env.store.root().to_path_buf();
    let log = root.join("provenance.log");
    let start = std::fs::metadata(&log).unwrap().len();
    let torn = b"LVP1\x40\x00\x00\x00torn";
    {
        use std::io::Write as _;
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(torn).unwrap();
    }
    // An earlier recovery died part way through copying the tail.
    let copy = root.join("torn").join(format!("provenance.log.{start}"));
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, &torn[..3]).unwrap();

    let store = env.reopen();
    store.recover().unwrap();
    assert_eq!(std::fs::read(&copy).unwrap(), torn, "the copy holds the whole tail");
    store.write_change(&Rev::Commit(&c.commit_id), &[("g", Some(b"y"))], "d", &p).unwrap();
    assert_consistent(&store);
}

#[test]
fn a_copied_store_uses_its_own_git_repository_whatever_the_original_recorded() {
    let env = Env::new(BackendKind::Git);
    let original = env.store.root().to_path_buf();
    let copy = env.dir.path().join("copy");
    let cp = std::process::Command::new("cp").arg("-R").arg(&original).arg(&copy).status().unwrap();
    assert!(cp.success());
    std::fs::write(copy.join("repo/store/git_target"), original.join("bridge").display().to_string()).unwrap();
    let copied = Repo::open(&copy, &opts(0)).unwrap();
    let c = copied.write_change(&Rev::Commit(&copied.root_commit_id()), &[("f", Some(b"x"))], "c", &prov("a")).unwrap();
    assert!(!env.store.git_dir().join("refs/jj").exists(), "the original's git repository is untouched");
    assert!(copied.git_dir().join("refs/jj/keep").join(&c.commit_id).exists());
    assert_consistent(&copied);
}

#[test]
fn a_change_whose_content_is_already_packed_publishes() {
    // The store writes no loose object for it, so there may not even be a directory one would be in.
    let env = Env::new(BackendKind::Git);
    let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
    source.commit(&[("a.txt", "packed\n")], "first");
    env.store.import_git_ref(&source.path, "refs/heads/main", "main", &prov("import")).unwrap();
    let files: &[(&str, Option<&[u8]>)] = &[("b.txt", Some(b"packed\n"))];
    let c = env.store.write_change(&Rev::Commit(&env.store.root_commit_id()), files, "c", &prov("a")).unwrap();
    assert_eq!(env.reopen().read_file(&Rev::Commit(&c.commit_id), "b.txt").unwrap().unwrap(), b"packed\n");
}

#[test]
fn history_that_breaks_gits_format_rules_is_not_reported_as_damage() {
    let env = Env::new(BackendKind::Git);
    let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
    source.commit(&[("a", "1\n")], "first");
    let blob = source.out(&["rev-parse", "HEAD:a"]);
    let raw_id: Vec<u8> = (0..20).map(|i| u8::from_str_radix(&blob[i * 2..i * 2 + 2], 16).unwrap()).collect();
    let mut unsorted = vec![];
    for name in ["z", "a"] {
        unsorted.extend_from_slice(format!("100644 {name}\0").as_bytes());
        unsorted.extend_from_slice(&raw_id);
    }
    let tree = source.git_stdin(&["hash-object", "-t", "tree", "-w", "--literally", "--stdin"], &unsorted);
    let commit = format!(
        "tree {tree}\nauthor A <a@example.com> 1700000000 +051800\ncommitter A <a@example.com> 1700000000 +0000\n\nold\n"
    );
    let commit = source.git_stdin(&["hash-object", "-t", "commit", "-w", "--literally", "--stdin"], commit.as_bytes());
    source.git(&["update-ref", "refs/heads/old", &commit]);
    env.store.import_git_ref(&source.path, "refs/heads/old", "old", &prov("import")).unwrap();
    assert_eq!(env.store.read_file(&Rev::Bookmark("old"), "z").unwrap().unwrap(), b"1\n");
    assert_consistent(&env.store);
}

#[test]
fn only_the_owners_recovery_moves_a_lock_never_opening_the_store() {
    let env = Env::new(BackendKind::Git);
    let lock = env.store.git_dir().join("packed-refs.lock");
    std::fs::write(&lock, "").unwrap();
    std::fs::File::options().write(true).open(&lock).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    let store = env.reopen();
    assert!(lock.exists(), "it may belong to a git paused since before the machine slept");
    assert_eq!(store.recover().unwrap().stale_locks, vec!["packed-refs.lock"]);
    assert!(!lock.exists());
}

#[test]
fn a_ref_lock_a_dead_fold_left_neither_stops_folding_nor_grows_the_chain() {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let mut tip = env.store.root_commit_id();
    let mut first = None;
    for i in 0..5 {
        let files: &[(&str, Option<&[u8]>)] = &[("f", Some(&[b'0' + i]))];
        tip = env.store.write_change(&Rev::Commit(&tip), files, "c", &p).unwrap().commit_id;
        first.get_or_insert(tip.clone());
    }
    let lock = env.store.git_dir().join("refs/jj/keep").join(format!("{}.lock", first.unwrap()));
    std::fs::write(&lock, "").unwrap();
    let chain = || {
        let mut git = std::process::Command::new("git");
        let out = git.arg("--git-dir").arg(env.store.git_dir()).args(["rev-list", "--first-parent", "refs/loom/kept"]);
        String::from_utf8(out.output().unwrap().stdout).unwrap().lines().count()
    };
    env.store.fold_keep_refs().unwrap();
    assert_eq!(env.store.keep_ref_count().unwrap(), 0);
    let grown = chain();
    env.store.fold_keep_refs().unwrap();
    assert_eq!(chain(), grown);
    assert_consistent(&env.store);
}

#[test]
fn a_fold_that_cannot_delete_refs_archives_nothing_twice_and_recovery_still_succeeds() {
    let policy = KeepPolicy { max_keep_refs: 3, check_every: 1000 };
    let env = env_with(policy);
    let p = prov("a");
    let mut tip = env.store.root_commit_id();
    for i in 0..5 {
        let files: &[(&str, Option<&[u8]>)] = &[("f", Some(&[b'0' + i]))];
        tip = env.store.write_change(&Rev::Commit(&tip), files, "c", &p).unwrap().commit_id;
    }
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").arg("--git-dir").arg(env.store.git_dir()).args(args).output();
        String::from_utf8(out.unwrap().stdout).unwrap()
    };
    // git rewrites `packed-refs` to delete a packed ref, and cannot while another git holds its lock.
    git(&["pack-refs", "--all"]);
    let lock = env.store.git_dir().join("packed-refs.lock");
    std::fs::write(&lock, "").unwrap();
    let mut chain = vec![];
    for _ in 0..3 {
        assert!(env.store.fold_keep_refs().is_err());
        chain.push(git(&["rev-parse", "refs/loom/kept"]));
    }
    assert!(chain.iter().all(|head| *head == chain[0]), "{chain:?}");
    let store = Repo::open(env.store.root(), &StoreOptions { keep: policy, ..opts(0) }).unwrap();
    store.recover().expect("the rest of recovery is done");
    assert!(store.maintenance_error().is_some(), "and the failed fold is reported");
    std::fs::remove_file(&lock).unwrap();
    store.recover().unwrap();
    assert_eq!((store.keep_ref_count().unwrap(), store.maintenance_error()), (0, None));
    assert_consistent(&store);
}

#[test]
fn fsck_reports_a_missing_published_commit_with_everything_else_it_finds() {
    let env = Env::new(BackendKind::Git);
    let root = env.store.root_commit_id();
    let write = |name: &str| {
        env.store.write_change(&Rev::Commit(&root), &[(name, Some(b"x"))], name, &prov("a")).unwrap().commit_id
    };
    let (gone, loose_end) = (write("f"), write("g"));
    let git_dir = env.store.git_dir();
    std::fs::remove_file(git_dir.join("objects").join(&gone[..2]).join(&gone[2..])).unwrap();
    std::fs::remove_file(git_dir.join("refs/jj/keep").join(&loose_end)).unwrap();
    for depth in [FsckDepth::Sample, FsckDepth::Full] {
        let problems = env.store.fsck(depth).expect("a report, not an error").problems;
        assert!(problems.iter().any(|p| p.contains(&gone)), "{problems:?}");
        assert!(problems.iter().any(|p| p.contains(&loose_end)), "{problems:?}");
    }
}

#[cfg(unix)]
#[test]
fn an_import_fails_when_it_cannot_make_sure_of_what_the_store_holds() {
    use std::os::unix::fs::PermissionsExt as _;
    let env = Env::new(BackendKind::Git);
    let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
    source.commit(&[("a.txt", "a\n")], "first");
    let objects = env.store.git_dir().join("objects");
    let held = (0..=0xff).map(|n| objects.join(format!("{n:02x}"))).find(|dir| !dir.exists()).unwrap();
    std::fs::create_dir(&held).unwrap();
    // As listing it fails in a process that has too many files open.
    let mode = |mode| std::fs::set_permissions(&held, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(0o000);
    let imported = env.store.import_git_ref(&source.path, "refs/heads/main", "t", &prov("import"));
    mode(0o755);
    assert!(imported.is_err(), "objects another process left may be in there");
    env.store.import_git_ref(&source.path, "refs/heads/main", "t", &prov("import")).unwrap();
    assert_consistent(&env.store);
}

#[test]
fn files_a_power_cut_damaged_in_an_older_store_are_set_aside_and_block_nothing() {
    for half in [false, true] {
        let env = Env::new(BackendKind::Git);
        let p = prov("a");
        let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
        source.commit(&[("dir/a.txt", "a\n"), ("b.txt", "b\n")], "first");
        env.store.import_git_ref(&source.path, "refs/heads/main", "t", &p).unwrap();
        let root = env.store.root_commit_id();
        let kept =
            env.store.write_change(&Rev::Commit(&root), &[("f", Some(b"kept\n"))], "kept", &p).unwrap().commit_id;
        let git_dir = env.store.git_dir();
        let cut = |path: &std::path::Path| {
            let bytes = std::fs::read(path).unwrap();
            std::fs::remove_file(path).unwrap();
            std::fs::write(path, if half { &bytes[..bytes.len() / 2] } else { b"" }).unwrap();
        };
        // A published commit whose keep ref was cut.
        cut(&git_dir.join("refs/jj/keep").join(&kept));
        // What a writer left that published nothing: a commit, its blob cut, and its keep ref, both whole.
        let next = source.commit(&[("dir/a.txt", "changed\n")], "second");
        for id in source.out(&["rev-list", "--objects", "--no-object-names", &next, "^HEAD^"]).lines() {
            let path = git_dir.join("objects").join(&id[..2]).join(&id[2..]);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::copy(source.path.join(".git/objects").join(&id[..2]).join(&id[2..]), &path).unwrap();
        }
        let blob = source.out(&["rev-parse", "HEAD:dir/a.txt"]);
        cut(&git_dir.join("objects").join(&blob[..2]).join(&blob[2..]));
        std::fs::write(git_dir.join("refs/jj/keep").join(&next), format!("{next}\n")).unwrap();
        let layout = env.store.root().join("store.toml");
        let text = std::fs::read_to_string(&layout).unwrap();
        std::fs::write(&layout, text.replace("format = 2", "format = 1").replace("min_readers = 2", "min_readers = 1"))
            .unwrap();

        let store = env.reopen();
        let torn = env.store.root().join("torn");
        assert_eq!(torn.join("objects").read_dir().unwrap().count(), 1, "half {half}: the blob");
        assert_eq!(torn.join("refs").read_dir().unwrap().count(), 2, "half {half}: both refs");
        assert_consistent(&store);
        store.maintain().unwrap();
        let imported = store.import_git_ref(&source.path, "refs/heads/main", "t", &p).unwrap();
        assert_eq!(imported.commit_id, next);
        assert_eq!(store.read_file(&Rev::Bookmark("t"), "dir/a.txt").unwrap().unwrap(), b"changed\n", "half {half}");
        assert_consistent(&store);
        assert!(std::fs::read_to_string(&layout).unwrap().contains("format = 2"), "looked at once");
    }
}
