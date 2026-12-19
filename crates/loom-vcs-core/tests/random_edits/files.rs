//! Reading and writing the files of a copy, as an agent does.

use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;

use super::model::{Entry, Tree};

pub(super) fn read_entry(path: &Path) -> Option<Entry> {
    let meta = path.symlink_metadata().ok()?;
    if meta.is_symlink() {
        return Some(Entry::Link(std::fs::read_link(path).unwrap().to_str().unwrap().into()));
    }
    if meta.is_dir() {
        let children = std::fs::read_dir(path).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
        let children = children.filter(|name| name != ".git" && name != ".gitignore");
        let dir: Tree = children.filter_map(|name| Some((name.clone(), read_entry(&path.join(&name))?))).collect();
        return Some(Entry::Dir(dir)).filter(|dir| *dir != Entry::Dir(Tree::new()));
    }
    let text = String::from_utf8(std::fs::read(path).unwrap()).unwrap();
    Some(Entry::File { text, executable: meta.permissions().mode() & 0o111 != 0 })
}

pub(super) fn remove(path: &Path) {
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path).unwrap(),
        Ok(_) => std::fs::remove_file(path).unwrap(),
        Err(_) => {}
    }
}

/// Makes `path` in `root` what `entry` says, whatever is there or above it now.
pub(super) fn put(root: &Path, path: &str, entry: Option<&Entry>) {
    let full = root.join(path);
    let parent = full.parent().unwrap();
    if entry.is_none() && !parent.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    remove(&full);
    if !parent.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        remove(parent);
        std::fs::create_dir(parent).unwrap();
    }
    match entry {
        None => {}
        Some(Entry::Link(target)) => symlink(target, &full).unwrap(),
        Some(Entry::File { text, executable }) => {
            std::fs::write(&full, text).unwrap();
            let mode = if *executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&full, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        Some(Entry::Dir(dir)) => {
            std::fs::create_dir(&full).unwrap();
            dir.iter().for_each(|(name, entry)| put(root, &format!("{path}/{name}"), Some(entry)));
        }
    }
}
