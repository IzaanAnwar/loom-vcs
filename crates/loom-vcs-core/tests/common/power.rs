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
//!
//! A copy (`copies/` under the cut) is on a disk of its own: an `order` or a `barrier` reaches only the disk it was
//! issued on. `Reordered` is one of the outcomes macOS allows without a barrier, where later work reaches the disk
//! and earlier work does not. Not modelled: any other such order, and removals in the store outside `wc/`, which stick.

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
    /// As `Gone`, and in an order the disks chose. On a copy's disk, new directories stay and new files do not;
    /// removed files stay removed and removed directories come back empty, while renamed ones stay renamed. In a
    /// working copy's state in the store, a removal its directory was not flushed and fenced after is undone.
    Reordered,
}

pub const UNFLUSHED: &[Unflushed] = &[Unflushed::Gone, Unflushed::Empty, Unflushed::Half, Unflushed::Reordered];

/// The disk of a path under the cut: a copy's, or the store's.
fn disk_of(root: &Path, path: &Path) -> &'static str {
    let plain = |p: &Path| PathBuf::from(p.to_string_lossy().trim_start_matches("/private"));
    let on_copy = plain(path).strip_prefix(plain(root)).is_ok_and(|rel| rel.starts_with("copies"));
    if on_copy { "copies" } else { "store" }
}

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
        out.dirs.insert(dir.strip_prefix(root).unwrap().to_path_buf(), file_key(dir).unwrap());
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let meta = entry.metadata().unwrap();
            if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.is_file() {
                let (key, content) = (file_key(&path).unwrap(), content_key(&path).unwrap());
                let now = FileNow { key, content, bytes: std::fs::read(&path).unwrap() };
                out.files.insert(path.strip_prefix(root).unwrap().to_path_buf(), now);
            }
        }
    }
    let mut out = Tree::default();
    walk(root, root, &mut out);
    out
}

/// What the journal shows as durable: content by key, and each directory's entries, by the directory's own key, when
/// it was last flushed and fenced.
#[derive(Default)]
struct Durable {
    contents: HashSet<String>,
    entries: HashMap<String, HashMap<String, String>>,
}

fn durable(journal: &Path, root: &Path) -> Durable {
    let mut out = Durable::default();
    let (mut contents, mut entries): (HashMap<_, Vec<_>>, HashMap<_, Vec<_>>) = Default::default();
    for line in std::fs::read_to_string(journal).unwrap_or_default().lines() {
        let mut fields = line.split('\t').map(str::to_string);
        let (tag, path) = (fields.next().unwrap(), fields.next().unwrap());
        let disk = disk_of(root, Path::new(&path));
        match tag.as_str() {
            "file" => contents.entry(disk).or_default().extend(fields.next()),
            "dir" => {
                let Some(dir) = fields.next() else { continue };
                let entry = |e: String| e.rsplit_once('=').map(|(name, key)| (name.to_string(), key.to_string()));
                entries.entry(disk).or_default().push((dir, fields.filter_map(entry).collect()));
            }
            // What reaches the disk before anything later, content and directory entries alike, is there wherever
            // anything later is.
            "order" => {
                out.contents.extend(contents.entry(disk).or_default().drain(..));
                out.entries.extend(entries.entry(disk).or_default().drain(..));
            }
            "barrier" => {
                out.contents.extend(contents.entry(disk).or_default().drain(..));
                out.entries.extend(entries.entry(disk).or_default().drain(..));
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
/// flushed or not, the worst case for anything that relied on the file, except as `Reordered` says.
pub fn power_cut(root: &Path, before: &Tree, journal: &Path, unflushed: Unflushed) {
    let durable = durable(journal, root);
    let lost_names = matches!(unflushed, Unflushed::Gone | Unflushed::Reordered);
    let on_copy = |path: &Path| unflushed == Unflushed::Reordered && disk_of(root, &root.join(path)) == "copies";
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
        if lost_names && !same_file && !(named(path, &now.key) && (on_copy(path) || dir_stays(&parent(path)))) {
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
    if lost_names {
        let gone: BTreeSet<&PathBuf> = after.dirs.keys().filter(|dir| !on_copy(dir) && !dir_stays(dir)).collect();
        for dir in gone.into_iter().rev() {
            if root.join(dir).exists() {
                std::fs::remove_dir_all(root.join(dir)).unwrap();
            }
        }
    }
    if unflushed == Unflushed::Reordered {
        // A directory renamed away is still there under its new name; only one that is gone comes back.
        let still_there: HashSet<&String> = after.dirs.values().collect();
        let gone = |(dir, key): &(&PathBuf, &String)| !after.dirs.contains_key(*dir) && !still_there.contains(key);
        for (dir, _) in before.dirs.iter().filter(gone).filter(|(dir, _)| on_copy(dir)) {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let in_state = |path: &Path| {
            let mut parts = path.components().map(|part| part.as_os_str().to_string_lossy().into_owned());
            parts.any(|part| part == "wc") && !on_copy(path)
        };
        for (path, was) in before.files.iter().filter(|(path, _)| !after.files.contains_key(*path) && in_state(path)) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let dir_key = before.dirs.get(&parent(path));
            let removed_for_good = dir_key
                .and_then(|key| durable.entries.get(key))
                .is_some_and(|entries| !entries.contains_key(name.as_ref()));
            if !removed_for_good && root.join(parent(path)).is_dir() {
                std::fs::write(root.join(path), &was.bytes).unwrap();
            }
        }
    }
}
