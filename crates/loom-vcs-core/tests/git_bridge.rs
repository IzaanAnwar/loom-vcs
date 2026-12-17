//! Git at the edges: import from a git clone is lossless and export is stable, for both commit stores.
//!
//! The fixture holds the git objects that break naive re-encoding: signed commits, an `encoding` header, a message
//! without a trailing newline, merges, executable files, symlinks, submodule entries, a non-canonical file mode and a
//! commit that already carries a `change-id` header.

mod common;

use std::path::Path;

#[cfg(feature = "native-store")]
use common::opts;
use common::{Env, prov};
#[cfg(feature = "native-store")]
use loom_vcs_core::engine::Repo as Store;
use loom_vcs_core::engine::{BackendKind, Rev};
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
    #[cfg(feature = "native-store")]
    let target = Repo::init_bare(&env.dir.path().join("target.git"));
    for (i, git_ref) in refs.iter().enumerate() {
        let want = source.out(&["rev-parse", &format!("{git_ref}^{{commit}}")]);
        let bookmark = format!("b{i}");
        env.store.import_git_ref(&source.path, git_ref, &bookmark, &prov("import")).unwrap();
        let got = env.store.export_git(&Rev::Bookmark(&bookmark)).unwrap();
        assert_eq!(got, want, "{git_ref} exports to its own git id");
        #[cfg(feature = "native-store")]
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

#[cfg(feature = "native-store")]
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

/// One commit per kind of git object that naive re-encoding breaks, each as its own ref on a shared base.
fn fidelity_corpus(path: &Path) -> (Repo, Vec<(&'static str, String)>) {
    let repo = Repo::init(path);
    let base = repo.commit(&[("a.txt", "a\n"), ("dir/b.txt", "b\n")], "base");
    repo.git(&["checkout", "--quiet", "-b", "side"]);
    let side = repo.commit(&[("side.txt", "side\n")], "side");
    repo.git(&["checkout", "--quiet", "main"]);
    let tree = repo.out(&["rev-parse", "HEAD^{tree}"]);
    let blob = repo.out(&["rev-parse", "HEAD:a.txt"]);
    let sub = repo.out(&["rev-parse", "HEAD:dir"]);
    let people = "author A <a@example.com> 1700000100 +0000\ncommitter A <a@example.com> 1700000100 +0000";
    let commit = |headers: &str, tree: &str, message: &[u8]| -> String {
        let mut raw = format!("tree {tree}\nparent {base}\n{people}\n{headers}\n").into_bytes();
        raw.extend_from_slice(message);
        repo.git_stdin(&["hash-object", "-t", "commit", "-w", "--stdin"], &raw)
    };
    let tree_of = |entries: &[(&str, &[u8], &str)]| -> String {
        let mut raw = vec![];
        for (mode, name, id) in entries {
            raw.extend_from_slice(format!("{mode} ").as_bytes());
            raw.extend_from_slice(name);
            raw.push(0);
            raw.extend(hex_bytes(id));
        }
        repo.git_stdin(&["hash-object", "-t", "tree", "-w", "--literally", "--stdin"], &raw)
    };
    repo.git(&["tag", "-a", "-m", "release", "t1", &side]);
    let tag = String::from_utf8(repo.cat("t1")).unwrap();
    let mergetag = format!("mergetag {}", tag.trim_end().replace('\n', "\n "));
    let mut merge = format!("tree {tree}\nparent {base}\nparent {side}\n{people}\n{mergetag}\n\nmerge tag t1\n");
    let merge_id = repo.git_stdin(&["hash-object", "-t", "commit", "-w", "--stdin"], merge.as_bytes());
    merge.clear();

    let corpus = vec![
        ("plain git commit", commit("", &tree, b"plain\n")),
        ("change-id header", commit("change-id zzzzzzzzzzzzzzzzyyyyyyyyyyyyyyyy\n", &tree, b"has a change id\n")),
        ("no trailing newline", commit("", &tree, b"no newline")),
        (
            "signed",
            commit(
                "gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEzBAABCAAdFiEE\n -----END PGP SIGNATURE-----\n",
                &tree,
                b"signed\n",
            ),
        ),
        ("mergetag", merge_id),
        ("encoding header, latin-1 bytes", commit("encoding ISO-8859-1\n", &tree, b"caf\xe9\n")),
        ("non-UTF-8 message, no header", commit("", &tree, b"caf\xe9\n")),
        ("mode 100664", commit("", &tree_of(&[("100664", b"odd.txt", &blob)]), b"odd mode\n")),
        ("zero-padded 040000", commit("", &tree_of(&[("040000", b"dir", &sub)]), b"zero-padded\n")),
        (
            "unsorted entries",
            commit("", &tree_of(&[("100644", b"z.txt", &blob), ("100644", b"a.txt", &blob)]), b"unsorted\n"),
        ),
        (
            "duplicate entries",
            commit("", &tree_of(&[("100644", b"a.txt", &blob), ("100644", b"a.txt", &blob)]), b"duplicate\n"),
        ),
        ("non-UTF-8 file name", commit("", &tree_of(&[("100644", b"caf\xe9.txt", &blob)]), b"latin-1 name\n")),
    ];
    for (i, (_, id)) in corpus.iter().enumerate() {
        repo.git(&["update-ref", &format!("refs/corpus/{i}"), id]);
    }
    (repo, corpus)
}

/// What happened to one corpus object on its way through a store.
#[derive(Debug, PartialEq, Eq)]
enum Fidelity {
    /// Imported, a descendant rewritten twice, and the object came back with its own id and bytes.
    RoundTrip,
    /// As `RoundTrip`, but only because the store kept the original git bytes (commit, and trees under it).
    RoundTripVerbatim { commit: bool, trees: usize },
    /// The store refused to import it.
    Refused,
    /// Imported, but a later step returned this error.
    Failed(&'static str),
    /// The engine panicked while building on top of it.
    Panicked,
}

fn through_a_rewrite(env: &Env, source: &Repo, i: usize, want: &str) -> Fidelity {
    // The panic message is still printed; the outcome is recorded so every entry gets checked.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rewrite_and_export(env, source, i, want)))
        .unwrap_or(Fidelity::Panicked)
}

fn rewrite_and_export(env: &Env, source: &Repo, i: usize, want: &str) -> Fidelity {
    let p = prov("t3");
    let bookmark = format!("c{i}");
    if env.store.import_git_ref(&source.path, &format!("refs/corpus/{i}"), &bookmark, &p).is_err() {
        return Fidelity::Refused;
    }
    let parent = Rev::Bookmark(&bookmark);
    let Ok(child) = env.store.write_change(&parent, &[("new.txt", Some(b"new\n"))], "child", &p) else {
        return Fidelity::Failed("writing a child");
    };
    let sibling = env.store.write_change(&parent, &[("sib.txt", Some(b"sib\n"))], "sibling", &p).unwrap();
    if env.store.rebase(&Rev::Change(&child.change_id), &Rev::Commit(&sibling.commit_id), &p).is_err() {
        return Fidelity::Failed("rebasing the child away");
    }
    let imported = env.store.show(&parent).unwrap().commit_id;
    if env.store.rebase(&Rev::Change(&child.change_id), &Rev::Commit(&imported), &p).is_err() {
        return Fidelity::Failed("rebasing the child back");
    }
    let target = Repo::init_bare(&env.dir.path().join(format!("t{i}.git")));
    let exported = match env.store.export_git_to(&Rev::Change(&child.change_id), &target.path) {
        Ok(id) => Repo::open(&target.path, source).out(&["rev-parse", &format!("{id}^")]),
        // The git backend's commits are git commits already; read the parent from its own repository.
        Err(_) => {
            let id = env.store.export_git(&Rev::Change(&child.change_id)).unwrap();
            Repo::open(&env.store.git_dir(), source).out(&["rev-parse", &format!("{id}^")])
        }
    };
    assert_eq!(exported, want, "corpus object {i} comes back with its own id");
    if let Some(v) = env.store.verbatim_git_objects(&parent).unwrap() {
        let back = Repo::open(&target.path, source);
        for object in all_objects(source, want) {
            assert_eq!(back.cat(&object), source.cat(&object), "object {object} of corpus entry {i}");
        }
        if v.commit || v.trees > 0 {
            return Fidelity::RoundTripVerbatim { commit: v.commit, trees: v.trees };
        }
    }
    Fidelity::RoundTrip
}

both_backends!(every_corpus_object_survives_a_rewrite_of_its_descendant, |kind| {
    let env = Env::new(kind);
    let (source, corpus) = fidelity_corpus(&env.dir.path().join("clone"));
    // A fresh store per entry: a panic inside the engine poisons the store handle's locks.
    let got: Vec<(&str, Fidelity)> = corpus
        .iter()
        .enumerate()
        .map(|(i, (name, id))| (*name, through_a_rewrite(&Env::new(kind), &source, i, id)))
        .collect();
    use Fidelity::*;
    #[cfg(feature = "native-store")]
    let verbatim = |commit, trees| RoundTripVerbatim { commit, trees };
    let want: Vec<(&str, Fidelity)> = match kind {
        BackendKind::Git => corpus
            .iter()
            // jj's git backend asserts on a tree that names an entry twice, and cannot read a tree with a file
            // name that is not UTF-8, so the import refuses both, by name, before jj ever reads them.
            .map(|(name, _)| {
                let outcome = match *name {
                    "duplicate entries" | "non-UTF-8 file name" => Refused,
                    _ => RoundTrip,
                };
                (*name, outcome)
            })
            .collect(),
        #[cfg(feature = "native-store")]
        BackendKind::Native => vec![
            ("plain git commit", verbatim(true, 0)),
            ("change-id header", RoundTrip),
            ("no trailing newline", verbatim(true, 0)),
            ("signed", verbatim(true, 0)),
            ("mergetag", verbatim(true, 0)),
            ("encoding header, latin-1 bytes", verbatim(true, 0)),
            ("non-UTF-8 message, no header", verbatim(true, 0)),
            ("mode 100664", verbatim(true, 1)),
            ("zero-padded 040000", verbatim(true, 1)),
            ("unsorted entries", verbatim(true, 1)),
            ("duplicate entries", Refused),
            ("non-UTF-8 file name", Refused),
        ],
    };
    assert_eq!(got, want);
});

#[test]
fn a_tree_jj_cannot_read_is_refused_by_name_and_kept_in_git_form() {
    let env = Env::new(BackendKind::Git);
    let (source, corpus) = fidelity_corpus(&env.dir.path().join("clone"));
    for (i, (name, id)) in corpus.iter().enumerate() {
        let want = match *name {
            "duplicate entries" => "twice",
            "non-UTF-8 file name" => "not UTF-8",
            _ => continue,
        };
        let err = env
            .store
            .import_git_ref(&source.path, &format!("refs/corpus/{i}"), &format!("c{i}"), &prov("t"))
            .expect_err(name);
        let message = err.to_string();
        assert!(matches!(err, loom_vcs_core::Error::Refused(_)), "{name}: {message}");
        assert!(message.contains(want) && message.contains(id), "{name}: {message}");
        let kept = Repo::open(&env.store.git_dir(), &source)
            .out(&["rev-parse", &format!("refs/loom/refused/loom/import/c{i}")]);
        assert_eq!(&kept, id, "{name}: the commit and its objects stay in the store");
        assert!(env.store.show(&Rev::Bookmark(&format!("c{i}"))).is_err(), "{name}: never shown to the engine");
    }
    // The store keeps working, and every other corpus object still imports.
    let plain = corpus.iter().position(|(n, _)| *n == "plain git commit").unwrap();
    env.store.import_git_ref(&source.path, &format!("refs/corpus/{plain}"), "plain", &prov("t")).unwrap();
    assert!(env.store.fsck(loom_vcs_core::engine::FsckDepth::Full).unwrap().problems.is_empty());
}
