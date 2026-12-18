//! What a power cut leaves of a store, worked out from the flush journal a child wrote.
//!
//! A file's content and its name are lost apart. A name is an entry of its directory: it stays if the directory was
//! flushed while it held that file, and the file system may keep it without that too. Content stays only if that very
//! file was flushed, so a name can outlive it and hold nothing or a part. Files are told apart by identity, not by
//! name, so a file flushed under one name and then renamed keeps its content. A rename is whole: a file whose new name
//! is lost is back under its old one.
//!
//! What another program flushes before it gives a file its name is not in the journal: jj's operations, metadata
//! tables, index and working-copy states.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use loom_vcs_core::fault::{content_key, file_key};

/// What is left of a file that was never flushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unflushed {
    /// Nothing, not even its name, unless its directory was flushed.
    Gone,
    /// Its name, with no content.
    Empty,
    /// Its name, with the first half of its content.
    Half,
}

pub const UNFLUSHED: &[Unflushed] = &[Unflushed::Gone, Unflushed::Empty, Unflushed::Half];

struct FileNow {
    key: String,
    content: String,
    bytes: Vec<u8>,
}

/// Every file under a directory, and every directory with its identity (the top one as the empty path).
#[derive(Default)]
pub struct Tree {
    files: BTreeMap<PathBuf, FileNow>,
    dirs: BTreeMap<PathBuf, String>,
}

pub fn tree_under(root: &Path) -> Tree {
    fn walk(root: &Path, dir: &Path, out: &mut Tree) {
        let key = file_key(&dir.symlink_metadata().unwrap());
        out.dirs.insert(dir.strip_prefix(root).unwrap().to_path_buf(), key);
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.is_file() {
                let now =
                    FileNow { key: file_key(&meta), content: content_key(&meta), bytes: std::fs::read(&path).unwrap() };
                out.files.insert(path.strip_prefix(root).unwrap().to_path_buf(), now);
            }
        }
    }
    let mut out = Tree::default();
    walk(root, root, &mut out);
    out
}

/// What the journal shows as durable: content by key, and each directory's entries, by the directory's own key, when
/// it was last flushed.
#[derive(Default)]
struct Durable {
    contents: HashSet<String>,
    entries: HashMap<String, HashMap<String, String>>,
}

fn durable(journal: &Path) -> Durable {
    let (mut out, mut contents, mut entries) = (Durable::default(), vec![], vec![]);
    for line in std::fs::read_to_string(journal).unwrap_or_default().lines() {
        let mut fields = line.split('\t').map(str::to_string);
        let (tag, _path) = (fields.next().unwrap(), fields.next().unwrap());
        match tag.as_str() {
            "file" => contents.extend(fields.next()),
            "dir" => {
                let Some(dir) = fields.next() else { continue };
                let entry = |e: String| e.rsplit_once('=').map(|(name, key)| (name.to_string(), key.to_string()));
                entries.push((dir, fields.filter_map(entry).collect()));
            }
            // Content that reaches the disk before anything later is there wherever a later name is.
            "order" => out.contents.extend(contents.drain(..)),
            "barrier" => {
                out.contents.extend(contents.drain(..));
                out.entries.extend(entries.drain(..));
            }
            other => panic!("unknown journal entry {other}"),
        }
    }
    out
}

/// Whether another program flushes the content of `path` before it gives the file that name.
fn flushed_by_others(path: &Path) -> bool {
    // Looked for from the store's own directory, which the cut may hold further down.
    ["repo/op_store", "repo/index", "repo/store/extra", "wc"].iter().any(|d| {
        path.starts_with(d) || path.components().next().is_some_and(|top| path.starts_with(Path::new(&top).join(d)))
    })
}

/// Takes from `root` everything written since `before` that the journal does not show as durable. A removal sticks,
/// flushed or not: the worst case for anything that relied on the file.
pub fn power_cut(root: &Path, before: &Tree, journal: &Path, unflushed: Unflushed) {
    let durable = durable(journal);
    let after = tree_under(root);
    let parent = |p: &Path| p.parent().map(Path::to_path_buf).unwrap_or_default();
    let named = |path: &Path, key: &str| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        durable.entries.get(&after.dirs[&parent(path)]).and_then(|dir| dir.get(name.as_ref())).is_some_and(|k| k == key)
    };
    let dir_stays = |dir: &Path| {
        let mut dir = dir.to_path_buf();
        while before.dirs.get(&dir) != after.dirs.get(&dir) {
            if !named(&dir, &after.dirs[&dir]) {
                return false;
            }
            dir = parent(&dir);
        }
        true
    };
    let old: HashMap<&str, &FileNow> = before.files.values().map(|f| (f.key.as_str(), f)).collect();
    let old_names: HashMap<&str, &PathBuf> = before.files.iter().map(|(path, f)| (f.key.as_str(), path)).collect();
    for (path, now) in &after.files {
        let was = before.files.get(path);
        if was.is_some_and(|was| was.content == now.content) {
            continue;
        }
        let same_file = was.is_some_and(|was| was.key == now.key);
        if unflushed == Unflushed::Gone && !same_file && !(named(path, &now.key) && dir_stays(&parent(path))) {
            let moved_from = old_names.get(now.key.as_str()).filter(|from| !after.files.contains_key(**from));
            if let Some(from) = moved_from {
                std::fs::create_dir_all(root.join(from).parent().unwrap()).unwrap();
                std::fs::rename(root.join(path), root.join(from)).unwrap();
            }
            match was {
                Some(was) => std::fs::write(root.join(path), &was.bytes).unwrap(),
                None if moved_from.is_none() => std::fs::remove_file(root.join(path)).unwrap(),
                None => {}
            }
            continue;
        }
        if durable.contents.contains(&now.content) || flushed_by_others(path) {
            continue;
        }
        // Written in place, a file keeps what it held before; anything after that is only as good as a new file's.
        let held = old.get(now.key.as_str()).map(|f| f.bytes.len()).filter(|n| *n <= now.bytes.len()).unwrap_or(0);
        let kept = held + if unflushed == Unflushed::Half { (now.bytes.len() - held) / 2 } else { 0 };
        let file = root.join(path);
        // git leaves its files read-only.
        let left = file.with_extension("left");
        std::fs::write(&left, &now.bytes[..kept]).unwrap();
        std::fs::rename(&left, &file).unwrap();
    }
    if unflushed == Unflushed::Gone {
        let gone: BTreeSet<&PathBuf> = after.dirs.keys().filter(|dir| !dir_stays(dir)).collect();
        for dir in gone.into_iter().rev() {
            if root.join(dir).exists() {
                std::fs::remove_dir_all(root.join(dir)).unwrap();
            }
        }
    }
}
