//! Signing: sealed changes are signed through the person's callback, snapshots never are, a commit can be signed
//! later as a store rewrite, and a signed commit keeps one git id.

mod common;

use std::sync::{Arc, Mutex};

use common::{Env, opts, prov};
use loom_vcs_core::engine::{BackendKind, Repo, Rev, SignFn, StoreOptions};
use loom_vcs_fixtures::write;

/// Armored like ssh output but without the final newline, so the store's normalisation is exercised.
const SIG: &str = "-----BEGIN SSH SIGNATURE-----\ntest\n-----END SSH SIGNATURE-----";

fn signing_env(calls: Arc<Mutex<usize>>, fail: bool) -> Env {
    let dir = loom_vcs_fixtures::scratch();
    let signer = SignFn(Arc::new(move |_data: &[u8]| {
        *calls.lock().unwrap() += 1;
        if fail { Err("the signing key is locked".to_string()) } else { Ok(SIG.as_bytes().to_vec()) }
    }));
    let store_opts = StoreOptions { signer: Some(signer), ..opts(7) };
    let store = Repo::init(&dir.path().join("store"), BackendKind::Git, &store_opts).unwrap();
    Env { dir, store }
}

/// The raw git commit, read from the store's bridge.
fn raw_commit(env: &Env, id: &str) -> String {
    let out = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(env.store.git_dir())
        .args(["cat-file", "commit", id])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

fn signed(env: &Env, id: &str) -> bool {
    raw_commit(env, id).contains("\ngpgsig -----BEGIN SSH SIGNATURE-----")
}

#[test]
fn sealing_a_change_signs_it_and_snapshots_are_never_signed() {
    let env = signing_env(Arc::new(Mutex::new(0)), false);
    let p = prov("a");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    write(&wc, "a.txt", "1\n");
    let snap = env.store.snapshot("w", &wc, &p).unwrap().change;
    assert!(!signed(&env, &snap.commit_id), "a snapshot");
    let described = env.store.describe("w", "first", &p).unwrap();
    assert!(signed(&env, &described.commit_id), "describe seals the change");
    write(&wc, "a.txt", "2\n");
    let edited = env.store.snapshot("w", &wc, &p).unwrap().change;
    assert!(!signed(&env, &edited.commit_id), "a snapshot after describe");
    let next = env.store.new_change("w", &p).unwrap();
    let sealed = env.store.show(&Rev::Change(&described.change_id)).unwrap();
    assert!(signed(&env, &sealed.commit_id), "new seals the change below it");
    assert_eq!(next.parent_commit_ids, vec![sealed.commit_id.clone()]);
    assert!(!signed(&env, &next.commit_id), "the new empty change");
    // The signature is part of the commit: it reads back whole and the commit keeps its id after reopening.
    assert!(raw_commit(&env, &sealed.commit_id).contains("-----END SSH SIGNATURE-----\n"));
    assert_eq!(env.reopen().show(&Rev::Change(&described.change_id)).unwrap().commit_id, sealed.commit_id);
}

#[test]
fn without_a_signing_callback_nothing_is_signed_and_signing_is_refused() {
    let env = Env::new(BackendKind::Git);
    let p = prov("a");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    let described = env.store.describe("w", "unsigned", &p).unwrap();
    assert!(!signed(&env, &described.commit_id));
    let err = env.store.sign(&Rev::Commit(&described.commit_id), &p).unwrap_err();
    assert!(matches!(err, loom_vcs_core::Error::Unavailable(_)), "{err}");
}

#[test]
fn signing_later_rewrites_the_commit_and_restacks_signed_descendants_still_signed() {
    let calls = Arc::new(Mutex::new(0));
    let env = signing_env(calls.clone(), false);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let parent = env.store.write_change(&Rev::Commit(&root), &[("p.txt", Some(b"p\n"))], "parent", &p).unwrap();
    assert!(!signed(&env, &parent.commit_id), "written outside sealing: unsigned");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, Some(&Rev::Commit(&parent.commit_id)), &p).unwrap();
    write(&wc, "c.txt", "c\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let child = env.store.describe("w", "child", &p).unwrap();
    assert!(signed(&env, &child.commit_id));

    let now = env.store.sign(&Rev::Change(&parent.change_id), &p).unwrap();
    assert_ne!(now.commit_id, parent.commit_id);
    assert!(signed(&env, &now.commit_id));
    let child_now = env.store.show(&Rev::Change(&child.change_id)).unwrap();
    assert_eq!(child_now.parent_commit_ids, vec![now.commit_id.clone()]);
    assert!(signed(&env, &child_now.commit_id), "a signed descendant is signed again when restacked");
    assert!(*calls.lock().unwrap() >= 3);
}

#[test]
fn a_failing_signing_callback_fails_sealing_and_changes_nothing() {
    let env = signing_env(Arc::new(Mutex::new(0)), true);
    let p = prov("a");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    write(&wc, "a.txt", "1\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let ops = env.store.oplog(100).unwrap();
    let before = env.store.show(&Rev::WorkingCopy("w")).unwrap();
    assert!(env.store.describe("w", "first", &p).is_err());
    assert_eq!(env.store.oplog(100).unwrap(), ops, "no operation was recorded");
    assert_eq!(env.store.show(&Rev::WorkingCopy("w")).unwrap(), before);
    // Snapshots never sign, so a locked key never stops saving.
    write(&wc, "a.txt", "2\n");
    env.store.snapshot("w", &wc, &p).unwrap();
}

/// A store whose signing key can be locked and unlocked, recording every payload it is asked to sign.
fn lockable_env(locked: Arc<std::sync::atomic::AtomicBool>, payloads: Arc<Mutex<Vec<Vec<u8>>>>) -> Env {
    let dir = loom_vcs_fixtures::scratch();
    let signer = SignFn(Arc::new(move |data: &[u8]| {
        payloads.lock().unwrap().push(data.to_vec());
        if locked.load(std::sync::atomic::Ordering::SeqCst) {
            Err("the signing key is locked".to_string())
        } else {
            Ok(SIG.as_bytes().to_vec())
        }
    }));
    let store =
        Repo::init(&dir.path().join("store"), BackendKind::Git, &StoreOptions { signer: Some(signer), ..opts(7) })
            .unwrap();
    Env { dir, store }
}

#[test]
fn saving_under_a_signed_change_never_needs_the_signing_key() {
    let locked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let env = lockable_env(locked.clone(), Arc::default());
    let p = prov("a");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    write(&wc, "a.txt", "1\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let parent = env.store.describe("w", "parent", &p).unwrap();
    env.store.new_change("w", &p).unwrap();
    write(&wc, "b.txt", "2\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let child = env.store.describe("w", "child", &p).unwrap();
    assert!(signed(&env, &child.commit_id));

    // Editing the parent restacks the signed child; with the key locked, saving still works.
    let parent_wc = env.wc_path("p");
    env.store.edit_working_copy("p", &parent_wc, &Rev::Change(&parent.change_id), &p).unwrap();
    locked.store(true, std::sync::atomic::Ordering::SeqCst);
    write(&parent_wc, "a.txt", "edited\n");
    env.store.snapshot("p", &parent_wc, &p).unwrap();
    let child_now = env.store.show(&Rev::Change(&child.change_id)).unwrap();
    assert_ne!(child_now.commit_id, child.commit_id, "restacked onto the edited parent");
    assert!(!signed(&env, &child_now.commit_id), "a restack under a snapshot is not signed");
}

#[test]
fn signing_a_parent_keeps_a_signed_child_signed_whoever_wrote_it() {
    let env = signing_env(Arc::new(Mutex::new(0)), false);
    let root = env.store.root_commit_id();
    let parent = env.store.write_change(&Rev::Commit(&root), &[("p.txt", Some(b"p\n"))], "parent", &prov("a")).unwrap();
    let child =
        env.store.write_change(&Rev::Commit(&parent.commit_id), &[("c.txt", Some(b"c\n"))], "child", &prov("b"));
    let child = child.unwrap();
    let signed_child = env.store.sign(&Rev::Commit(&child.commit_id), &prov("b")).unwrap();
    assert!(signed(&env, &signed_child.commit_id));

    let now = env.store.sign(&Rev::Change(&parent.change_id), &prov("a")).unwrap();
    let child_now = env.store.show(&Rev::Change(&child.change_id)).unwrap();
    assert_eq!(child_now.parent_commit_ids, vec![now.commit_id.clone()]);
    assert!(signed(&env, &child_now.commit_id), "the child another agent wrote keeps its signature");
}

/// Signing rewrites a commit, so one another repository made is not this store's to sign.
#[test]
fn a_commit_from_git_is_not_signed_here() {
    let env = signing_env(Arc::new(Mutex::new(0)), false);
    let source = loom_vcs_fixtures::git::Repo::init(&env.dir.path().join("clone"));
    let theirs = source.commit(&[("t.txt", "t\n")], "theirs");
    env.store.import_git_ref(&source.path, "refs/heads/main", "main", &prov("a")).unwrap();
    let err = env.store.sign(&Rev::Commit(&theirs), &prov("a")).unwrap_err();
    assert!(matches!(err, loom_vcs_core::Error::Immutable(_)), "{err}");
    assert!(!signed(&env, &theirs));
}

#[test]
fn each_commit_is_signed_once() {
    let payloads = Arc::new(Mutex::new(vec![]));
    let env = lockable_env(Arc::default(), payloads.clone());
    let p = prov("a");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    write(&wc, "a.txt", "1\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let described = env.store.describe("w", "first", &p).unwrap();
    assert!(signed(&env, &described.commit_id));
    let asked = payloads.lock().unwrap().clone();
    assert!(!asked.is_empty());
    let distinct: std::collections::BTreeSet<_> = asked.iter().collect();
    assert_eq!(distinct.len(), asked.len(), "one prompt per payload");
}

#[test]
fn the_root_commit_cannot_be_signed() {
    let env = signing_env(Arc::new(Mutex::new(0)), false);
    let root = env.store.root_commit_id();
    let err = env.store.sign(&Rev::Commit(&root), &prov("a")).unwrap_err();
    assert!(err.to_string().contains("root commit"), "{err}");
}
