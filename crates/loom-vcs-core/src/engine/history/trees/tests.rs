use super::*;
use crate::engine::model::{Identity, Repo, StoreOptions};
use crate::engine::store::BackendKind;
use crate::network::Network;

fn trees() -> (tempfile::TempDir, Repo, JjTrees) {
    let dir = tempfile::tempdir().unwrap();
    let opts = StoreOptions {
        identity: Identity { name: "T".into(), email: "t@example.com".into() },
        fixed_time: Some("2026-01-02T03:04:05Z".into()),
        id_seed: Some(5),
        keep: Default::default(),
        signer: None,
        network: Network::isolated(),
    };
    let repo = Repo::init(&dir.path().join("store"), BackendKind::Git, &opts).unwrap();
    let trees = JjTrees::new(repo.jj_store().clone());
    (dir, repo, trees)
}

fn with(trees: &mut JjTrees, files: &[(&str, &str)]) -> TreeId {
    let empty = trees.empty_tree().unwrap();
    let edits: Vec<_> = files.iter().map(|(p, b)| (p.to_string(), Some(File::normal(b.as_bytes())))).collect();
    trees.edit(&empty, &edits).unwrap()
}

fn git_id(trees: &JjTrees, id: &TreeId) -> jj_lib::backend::TreeId {
    trees.merged(id).unwrap().tree_ids().as_resolved().unwrap().clone()
}

/// A conflicted tree with `sides` sides over distinct terms.
fn conflicted(trees: &mut JjTrees, sides: usize) -> (TreeId, Merge<jj_lib::backend::TreeId>) {
    let mut terms = vec![];
    for n in 0..2 * sides - 1 {
        let term = with(trees, &[("f", &format!("term {n}\n"))]);
        terms.push(git_id(trees, &term));
    }
    let terms = Merge::from_vec(terms);
    let tree = MergedTree::new(trees.store.clone(), terms.clone(), ConflictLabels::unlabeled());
    (trees.intern(&tree).unwrap(), terms)
}

#[test]
fn a_tree_keeps_each_file_kind_and_a_diff_names_only_what_differs() {
    let (_dir, _repo, mut trees) = trees();
    let empty = trees.empty_tree().unwrap();
    let tool = File { kind: FileKind::Executable, bytes: b"#!/bin/sh\n"[..].into() };
    let link = File { kind: FileKind::Symlink, bytes: b"tool"[..].into() };
    let files = [("bin/tool", tool.clone()), ("link", link.clone()), ("a.txt", File::normal(&b"a"[..]))];
    let edits: Vec<_> = files.iter().map(|(p, f)| (p.to_string(), Some(f.clone()))).collect();
    let first = trees.edit(&empty, &edits).unwrap();
    assert_eq!(trees.file(&first, "bin/tool").unwrap(), Some(tool.clone()));
    assert_eq!(trees.file(&first, "link").unwrap(), Some(link));
    assert_eq!(trees.file(&first, "bin").unwrap(), None, "a directory is not a file");

    let normal = File::normal(tool.bytes.clone());
    let second = trees.edit(&first, &[("bin/tool".into(), Some(normal.clone())), ("a.txt".into(), None)]).unwrap();
    let diff = trees.diff(&first, &second).unwrap();
    assert_eq!(diff, vec![("a.txt".to_string(), None), ("bin/tool".to_string(), Some(normal))]);
    assert_eq!(trees.diff(&second, &second).unwrap(), vec![]);
    assert_eq!(trees.diff(&empty, &first).unwrap().len(), 3);
    let kinds = [("a.txt", FileKind::Normal), ("bin/tool", FileKind::Executable), ("link", FileKind::Symlink)];
    assert_eq!(trees.paths(&first).unwrap(), kinds.map(|(p, k)| (p.to_string(), k)));
}

#[test]
fn a_five_sided_conflict_tree_round_trips() {
    let (_dir, _repo, mut trees) = trees();
    let (id, terms) = conflicted(&mut trees, 5);
    assert_eq!(id.as_bytes()[0], CONFLICTED);
    assert_eq!(trees.merged(&id).unwrap().tree_ids(), &terms, "every term, in order");
    let resolved = with(&mut trees, &[("f", "x\n")]);
    assert_eq!(resolved.as_bytes().len(), 20, "a resolved tree is its git id");
}

#[test]
fn equal_content_has_one_id_whatever_its_labels_or_shape() {
    let (_dir, _repo, mut trees) = trees();
    let (a, b) = (with(&mut trees, &[("f", "a\n")]), with(&mut trees, &[("f", "b\n")]));
    let (ga, gb) = (git_id(&trees, &a), git_id(&trees, &b));
    let unsimplified = Merge::from_vec(vec![ga.clone(), gb.clone(), gb.clone()]);
    let tree = MergedTree::new(trees.store.clone(), unsimplified, ConflictLabels::unlabeled());
    assert_eq!(trees.intern(&tree).unwrap(), a, "[a, b, b] is a");

    let (conflict, terms) = conflicted(&mut trees, 2);
    let labels = ConflictLabels::from_vec(vec!["ours".into(), "base".into(), "theirs".into()]);
    let labeled = MergedTree::new(trees.store.clone(), terms, labels);
    assert_eq!(trees.intern(&labeled).unwrap(), conflict, "labels stay out of the id");
}

#[test]
fn an_edit_back_to_the_base_gives_the_base_id() {
    let (_dir, _repo, mut trees) = trees();
    let (conflict, _) = conflicted(&mut trees, 3);
    for base in [with(&mut trees, &[("f", "1\n"), ("g", "g\n")]), conflict] {
        let edited = trees.edit(&base, &[("g".into(), Some(File::normal(&b"changed\n"[..])))]).unwrap();
        assert_ne!(edited, base);
        let original = trees.file(&base, "g").unwrap();
        let back = trees.edit(&edited, &[("g".into(), original)]).unwrap();
        assert_eq!(back, base);
    }
}

#[test]
fn a_gitlink_survives_edits_and_is_never_read_inside() {
    let (_dir, repo, mut trees) = trees();
    let pinned = hex_bytes(&repo.root_commit_id());
    let gitlink = File { kind: FileKind::Gitlink, bytes: pinned.clone().into() };
    let empty = trees.empty_tree().unwrap();
    let tree = trees.edit(&empty, &[("vendor/lib".into(), Some(gitlink.clone()))]).unwrap();
    let tree = trees.edit(&tree, &[("a.txt".into(), Some(File::normal(&b"a"[..])))]).unwrap();
    assert_eq!(trees.file(&tree, "vendor/lib").unwrap(), Some(gitlink));
    let kinds = trees.paths(&tree).unwrap();
    assert!(kinds.contains(&("vendor/lib".to_string(), FileKind::Gitlink)), "{kinds:?}");
    let short = File { kind: FileKind::Gitlink, bytes: pinned[..4].into() };
    assert!(trees.edit(&tree, &[("other".into(), Some(short))]).is_err(), "a gitlink pins a whole commit id");
}

fn hex_bytes(hex: &str) -> Vec<u8> {
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect()
}
