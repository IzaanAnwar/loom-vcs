//! Git at the edges: import from a git clone is lossless and export is stable, for both commit stores.
//!
//! The fixture holds the git objects that break naive re-encoding: signed commits, an `encoding` header, a message
//! without a trailing newline, merges, executable files, symlinks, submodule entries, a non-canonical file mode and a
//! commit that already carries a `change-id` header.

mod common;

use std::path::Path;

use common::{Env, opts, prov};
use loom_vcs_core::engine::{BackendKind, Rev, Store};
use loom_vcs_fixtures::git::Repo;
use loom_vcs_fixtures::write;

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect()
}

/// Builds the fixture; returns the repo and the refs to import.
fn unusual_repo(path: &Path) -> (Repo, Vec<String>) {
    let repo = Repo::init(path);
    repo.commit(&[("a.txt", "a\n"), ("dir/b.txt", "b\n")], "first");
    write(&repo.path, "run.sh", "#!/bin/sh\n");
    repo.git(&["add", "run.sh"]);
    repo.git(&["update-index", "--chmod=+x", "run.sh"]);
    #[cfg(unix)]
    std::os::unix::fs::symlink("a.txt", repo.path.join("link")).unwrap();
    let first = repo.out(&["rev-parse", "HEAD"]);
    repo.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{first},vendor/sub")]);
    repo.commit(&[], "exec, symlink and a submodule entry");
    repo.git(&["checkout", "--quiet", "-b", "side", &first]);
    repo.commit(&[("side.txt", "side\n")], "side work");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.git(&["merge", "--quiet", "--no-ff", "-m", "merge side", "side"]);
    repo.git(&["-c", "i18n.commitEncoding=ISO-8859-1", "commit", "--quiet", "--allow-empty", "-m", "latin-1 header"]);
    let head = repo.out(&["rev-parse", "HEAD"]);
    let tree = repo.out(&["rev-parse", "HEAD^{tree}"]);
    let signed = format!(
        "tree {tree}\nparent {head}\nauthor Signer <s@example.com> 1700000000 -0000\ncommitter Signer <s@example.com> 1700000000 +0530\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n -----END PGP SIGNATURE-----\n\nsigned, no trailing newline"
    );
    let signed_id = repo.git_stdin(&["hash-object", "-t", "commit", "-w", "--stdin"], signed.as_bytes());
    // A tree with mode 100664, which git accepts from old repositories but never writes today.
    let blob = repo.out(&["rev-parse", "HEAD:a.txt"]);
    let mut odd_tree = b"100664 odd.txt\0".to_vec();
    odd_tree.extend(hex_bytes(&blob));
    let odd_tree_id = repo.git_stdin(&["hash-object", "-t", "tree", "-w", "--literally", "--stdin"], &odd_tree);
    let odd_commit = format!(
        "tree {odd_tree_id}\nparent {signed_id}\nauthor A <a@example.com> 1700000100 +0000\ncommitter A <a@example.com> 1700000100 +0000\n\nodd mode\n"
    );
    let odd_id = repo.git_stdin(&["hash-object", "-t", "commit", "-w", "--stdin"], odd_commit.as_bytes());
    let with_change_id = format!(
        "tree {tree}\nparent {odd_id}\nauthor A <a@example.com> 1700000200 +0100\ncommitter A <a@example.com> 1700000200 +0100\nchange-id zzzzzzzzzzzzzzzzyyyyyyyyyyyyyyyy\n\nhas a change id\n"
    );
    let cid = repo.git_stdin(&["hash-object", "-t", "commit", "-w", "--stdin"], with_change_id.as_bytes());
    repo.git(&["update-ref", "refs/heads/unusual", &cid]);
    repo.git(&["tag", "-a", "-m", "annotated", "v1", "side"]);
    (repo, vec!["refs/heads/unusual".into(), "refs/heads/side".into(), "refs/tags/v1".into()])
}

fn all_objects(repo: &Repo, tip: &str) -> Vec<String> {
    let mut objects: Vec<String> =
        repo.out(&["rev-list", "--objects", tip]).lines().map(|l| l.split(' ').next().unwrap().to_string()).collect();
    objects.sort();
    objects
}

both_backends!(import_from_a_git_clone_then_export_gives_back_every_object_byte_for_byte, |kind| {
    let env = Env::new(kind);
    let (source, refs) = unusual_repo(&env.dir.path().join("clone"));
    let target = Repo::init_bare(&env.dir.path().join("target.git"));
    for (i, git_ref) in refs.iter().enumerate() {
        let want = source.out(&["rev-parse", &format!("{git_ref}^{{commit}}")]);
        let bookmark = format!("b{i}");
        env.store.import_git_ref(&source.path, git_ref, &bookmark, &prov("import")).unwrap();
        let got = env.store.export_git(&Rev::Bookmark(&bookmark)).unwrap();
        assert_eq!(got, want, "{git_ref} exports to its own git id");
        if kind == BackendKind::Native {
            let fresh = env.store.export_git_to(&Rev::Bookmark(&bookmark), &target.path).unwrap();
            assert_eq!(fresh, want, "{git_ref} exports to the same id into a new repository");
            for object in all_objects(&source, &want) {
                assert_eq!(target.cat(&object), source.cat(&object), "object {object} under {git_ref}");
            }
        }
    }
});

both_backends!(a_commit_imported_twice_is_one_commit, |kind| {
    let env = Env::new(kind);
    let (source, _) = unusual_repo(&env.dir.path().join("clone"));
    let a = env.store.import_git_ref(&source.path, "refs/heads/unusual", "one", &prov("import")).unwrap();
    let b = env.store.import_git_ref(&source.path, "refs/heads/unusual", "two", &prov("import")).unwrap();
    assert_eq!(a, b);
});

#[test]
fn the_same_native_change_always_exports_to_the_same_git_commit() {
    let env = Env::new(BackendKind::Native);
    let p = prov("a");
    let wc = env.wc_path("w");
    env.store.add_working_copy("w", &wc, None, &p).unwrap();
    write(&wc, "x.txt", "x\n");
    write(&wc, "bin/tool", "#!/bin/sh\n");
    env.store.snapshot("w", &wc, &p).unwrap();
    let change = env.store.describe("w", "a change\n\nwith a body\n", &p).unwrap();
    let rev = Rev::Change(&change.change_id);
    let first = env.store.export_git(&rev).unwrap();
    let elsewhere = Repo::init_bare(&env.dir.path().join("elsewhere.git"));
    assert_eq!(env.store.export_git_to(&rev, &elsewhere.path).unwrap(), first);
    assert_eq!(env.reopen().export_git(&rev).unwrap(), first);

    // Another store gets the change by bundle and exports the same commit.
    let other = Env::with_seed(BackendKind::Native, 99);
    let bundle = env.dir.path().join("b.bundle");
    env.store.bundle_export(&rev, &[], &bundle).unwrap();
    other.store.bundle_import(&bundle, &p).unwrap();
    assert_eq!(other.store.export_git(&rev).unwrap(), first);

    // Importing the exported commit back gives the very same change and commit: no duplicate, no divergence.
    let out = Repo::open(&env.store.git_dir(), &elsewhere);
    out.git(&["update-ref", "refs/heads/published", &first]);
    let third = Store::init(&env.dir.path().join("third"), BackendKind::Native, &opts(5)).unwrap();
    let back = third.import_git_ref(&env.store.git_dir(), "refs/heads/published", "p", &p).unwrap();
    assert_eq!(back.change_id, change.change_id);
    assert_eq!(back.commit_id, change.commit_id);

    // A change that changes exports to a different commit.
    let edited = env.store.describe("w", "a different message\n", &p).unwrap();
    assert_ne!(env.store.export_git(&Rev::Commit(&edited.commit_id)).unwrap(), first);
}

both_backends!(a_conflicted_change_is_never_exported, |kind| {
    let env = Env::new(kind);
    let p = prov("a");
    let root = env.store.root_commit_id();
    let base = env.store.write_change(&Rev::Commit(&root), &[("f", Some(b"0\n"))], "base", &p).unwrap();
    let left = env.store.write_change(&Rev::Commit(&base.commit_id), &[("f", Some(b"left\n"))], "left", &p).unwrap();
    let right = env.store.write_change(&Rev::Commit(&base.commit_id), &[("f", Some(b"right\n"))], "right", &p).unwrap();
    env.store.rebase(&Rev::Commit(&right.commit_id), &Rev::Commit(&left.commit_id), &p).unwrap();
    let conflicted = env.store.show(&Rev::Change(&right.change_id)).unwrap();
    assert_eq!(conflicted.conflicted_paths, vec!["f"]);
    assert!(env.store.export_git(&Rev::Change(&right.change_id)).is_err());
});
