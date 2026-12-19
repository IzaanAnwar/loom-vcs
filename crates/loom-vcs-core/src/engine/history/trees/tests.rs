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

/// A resolved tree's git id may start with any byte, the conflict marker's among them; it still reads back as the
/// resolved tree it is, and its git tree is found.
#[test]
fn a_resolved_tree_whose_git_id_starts_with_the_conflict_marker_reads_back_resolved() {
    let (_dir, _repo, mut trees) = trees();
    let id =
        (0..).map(|n| with(&mut trees, &[("f", &format!("{n}\n"))])).find(|id| id.as_bytes()[0] == CONFLICTED).unwrap();
    assert_eq!(git_tree_of(&id).unwrap().as_bytes(), id.as_bytes());
    let merged = trees.merged(&id).unwrap();
    assert_eq!(merged.tree_ids().as_resolved().map(|tree| tree.as_bytes()), Some(id.as_bytes()));
    assert!(trees.file(&id, "f").unwrap().is_some());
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

/// A tree whose `f` is in conflict between `sides` sides, each changing the middle line of a common base.
fn text_conflict(trees: &mut JjTrees, sides: usize) -> TreeId {
    let mut terms = vec![];
    for n in 0..2 * sides - 1 {
        let middle = if n % 2 == 0 { format!("side {}", n / 2) } else { "base".to_string() };
        let term = with(trees, &[("f", &format!("a\n{middle}\nc\n")), ("g", "g\n")]);
        terms.push(git_id(trees, &term));
    }
    let tree = MergedTree::new(trees.store.clone(), Merge::from_vec(terms), ConflictLabels::unlabeled());
    trees.intern(&tree).unwrap()
}

fn text_of(trees: &JjTrees, tree: &TreeId, path: &str) -> String {
    String::from_utf8(trees.file(tree, path).unwrap().unwrap().bytes.into_vec()).unwrap()
}

fn set(trees: &mut JjTrees, tree: &TreeId, path: &str, text: &str) -> TreeId {
    trees.edit(tree, &[(path.into(), Some(File::normal(text.as_bytes())))]).unwrap()
}

#[test]
fn markers_read_back_as_the_same_conflict_with_two_and_three_sides() {
    let (_dir, _repo, mut trees) = trees();
    for sides in [2, 3] {
        let tree = text_conflict(&mut trees, sides);
        let text = text_of(&trees, &tree, "f");
        assert!(text.contains("<<<<<<<") && text.contains("side 0") && text.contains("base"), "{text}");
        assert_eq!(set(&mut trees, &tree, "f", &text), tree, "{sides} sides");
    }
}

#[test]
fn an_edit_inside_one_side_updates_that_side_and_keeps_the_conflict() {
    let (_dir, _repo, mut trees) = trees();
    let tree = text_conflict(&mut trees, 2);
    let text = text_of(&trees, &tree, "f").replace("side 1\n", "side 1, edited\n");
    let edited = set(&mut trees, &tree, "f", &text);
    assert_eq!(edited.as_bytes()[0], CONFLICTED, "still a conflict");
    let terms = trees.merged(&edited).unwrap().tree_ids().clone();
    let theirs = trees.intern(&MergedTree::resolved(trees.store.clone(), terms.get_add(1).unwrap().clone())).unwrap();
    assert_eq!(text_of(&trees, &theirs, "f"), "a\nside 1, edited\nc\n");
    assert_eq!(trees.markers_left(&tree, &edited).unwrap(), Vec::<String>::new());
}

#[test]
fn a_broken_marker_or_a_setext_underline_resolves_with_markers_left() {
    let (_dir, _repo, mut trees) = trees();
    let tree = text_conflict(&mut trees, 2);
    let text = text_of(&trees, &tree, "f");
    let end = text.lines().find(|l| l.starts_with(">>>>>>>")).unwrap().to_string() + "\n";
    let partial = text.replace(&end, "");
    let underline = text.replace("side 0\n", "Title\n=======\nside 0\n");
    for broken in [partial, underline] {
        let edited = set(&mut trees, &tree, "f", &broken);
        assert_eq!(edited.as_bytes().len(), 20, "resolved: {broken}");
        assert_eq!(text_of(&trees, &edited, "f"), broken, "the bytes are kept as written");
        assert_eq!(trees.markers_left(&tree, &edited).unwrap(), vec!["f".to_string()], "{broken}");
    }
    let clean = set(&mut trees, &tree, "f", "a\nside 0\nc\n");
    assert_eq!(trees.markers_left(&tree, &clean).unwrap(), Vec::<String>::new(), "a clean resolution");
}

#[test]
fn markers_in_a_path_that_was_not_conflicted_stay_text() {
    let (_dir, _repo, mut trees) = trees();
    let tree = text_conflict(&mut trees, 2);
    let markers = "<<<<<<< x\nours\n=======\ntheirs\n>>>>>>> y\n";
    for base in [with(&mut trees, &[("g", "g\n")]), tree] {
        let edited = set(&mut trees, &base, "g", markers);
        assert_eq!(text_of(&trees, &edited, "g"), markers);
        let value = block_on(trees.merged(&edited).unwrap().path_value(&repo_path("g").unwrap())).unwrap();
        assert!(value.is_resolved(), "g is content, not a conflict");
        assert_eq!(trees.markers_left(&base, &edited).unwrap(), Vec::<String>::new());
    }
}

/// The marker length is the one the conflict was written with, never read from the text: a person's own longer run of
/// `<` cannot hide the real markers.
#[test]
fn a_longer_marker_like_line_of_a_person_never_hides_the_real_markers() {
    let (_dir, _repo, mut trees) = trees();
    let tree = text_conflict(&mut trees, 2);
    let text = text_of(&trees, &tree, "f");
    let edited = set(&mut trees, &tree, "f", &format!("<<<<<<<<<<<<\n{text}"));
    assert_eq!(edited.as_bytes()[0], CONFLICTED, "still a conflict");
    assert!(text_of(&trees, &edited, "f").starts_with("<<<<<<<<<<<<\n"), "the person's line is content");
}
