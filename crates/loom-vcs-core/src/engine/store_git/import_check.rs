//! Git objects the engine cannot build on, found before they reach it.
//!
//! git accepts trees that jj's git backend cannot read: a tree that names one entry twice makes it panic, and an
//! entry name that is not UTF-8 (or is empty, `.`, `..` or contains `/`) cannot become a path. An import checks every
//! tree it brings in and refuses a ref that reaches such a tree, with a message naming the tree and the entry. The
//! objects themselves stay in the bridge under `refs/loom/refused/`, so nothing the source had is lost.

use std::collections::HashSet;
use std::path::Path;

use crate::error::{EngineContext as _, Error, Result};
use crate::git_cmd;

/// Why a tree cannot be imported, in words for the person.
fn tree_problem(data: &[u8], hash: gix::hash::Kind) -> Option<String> {
    let mut names = HashSet::new();
    for entry in gix::objs::TreeRefIter::from_bytes(data, hash) {
        let Ok(entry) = entry else { return Some("it does not parse as a git tree".into()) };
        let name: &[u8] = entry.filename.as_ref();
        let shown = String::from_utf8_lossy(name).into_owned();
        if std::str::from_utf8(name).is_err() {
            return Some(format!("the entry name {:?} is not UTF-8 (bytes {})", shown, hex(name)));
        }
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Some(format!("the entry name {shown:?} is not a valid path component"));
        }
        if !names.insert(name.to_vec()) {
            return Some(format!("it names the entry {shown:?} twice"));
        }
    }
    None
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Refs whose history was not validated: refused tips and staging refs of transfers still being checked. Their
/// trees are never taken as already checked.
const UNCHECKED: &[&str] = &["refs/loom/refused/*", "refs/loom/incoming/*", "refs/loom/bundle-in/*"];

fn unchecked() -> impl Iterator<Item = String> {
    UNCHECKED.iter().map(|p| format!("--exclude={p}"))
}

/// Checks every tree reachable from `tip` that no validated ref already reaches.
pub(crate) fn check_new_trees(git_dir: &Path, tip: &str) -> Result<Option<String>> {
    first_bad_tree(git_dir, [tip.to_string(), "--not".into()].into_iter().chain(unchecked()).chain(["--all".into()]))
}

/// Checks every tree the engine can reach: those of every ref but the refused and staged ones.
pub(crate) fn check_all_trees(git_dir: &Path) -> Result<Option<String>> {
    first_bad_tree(git_dir, unchecked().chain(["--all".into()]))
}

fn first_bad_tree(git_dir: &Path, revisions: impl Iterator<Item = String>) -> Result<Option<String>> {
    let list = ["rev-list", "--objects", "--no-object-names", "--filter=object:type=tree"];
    let out = git_cmd::run(git_dir, list.into_iter().map(String::from).chain(revisions))?;
    let repo = gix::open_opts(git_dir, gix::open::Options::isolated()).ctx("opening the bridge")?;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let id = gix::ObjectId::from_hex(line.trim().as_bytes())
            .map_err(|e| Error::Engine { context: "reading rev-list".into(), message: e.to_string() })?;
        let object = repo.find_object(id).ctx("reading an imported object")?;
        if object.kind != gix::objs::Kind::Tree {
            continue;
        }
        if let Some(problem) = tree_problem(&object.data, repo.object_hash()) {
            return Ok(Some(format!("tree {id}: {problem}")));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut raw = vec![];
        for (mode, name) in entries {
            raw.extend_from_slice(format!("{mode} ").as_bytes());
            raw.extend_from_slice(name);
            raw.push(0);
            raw.extend_from_slice(&[0x11; 20]);
        }
        raw
    }

    #[test]
    fn trees_jj_cannot_read_are_named_and_others_pass() {
        let sha1 = gix::hash::Kind::Sha1;
        assert_eq!(tree_problem(&tree(&[("100644", b"a.txt"), ("100644", b"b.txt")]), sha1), None);
        assert!(tree_problem(&tree(&[("100644", b"a.txt"), ("100644", b"a.txt")]), sha1).unwrap().contains("twice"));
        assert!(tree_problem(&tree(&[("100644", b"caf\xe9.txt")]), sha1).unwrap().contains("not UTF-8"));
        assert!(tree_problem(&tree(&[("100644", b"..")]), sha1).unwrap().contains("not a valid path"));
        // Unsorted and odd-mode trees are git's business, not a reason to refuse: jj reads them.
        assert_eq!(tree_problem(&tree(&[("100644", b"z"), ("100644", b"a")]), sha1), None);
        assert_eq!(tree_problem(&tree(&[("100664", b"odd")]), sha1), None);
    }
}
