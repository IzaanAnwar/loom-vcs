//! Moving finished files into a working copy.
//!
//! Files are written in a hidden directory beside the working copy and renamed into it, so nobody ever sees half a
//! file there, and a process killed while it writes leaves the working copy as it was.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::StreamExt as _;
use jj_lib::backend::{CopyId, MergedTreeValue, MergedTreeValueExt as _, TreeValue};
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::conflicts::{
    MIN_CONFLICT_MARKER_LEN, MaterializedFileConflictValue, MaterializedTreeValue, materialize_tree_value,
    parse_conflict, update_from_content,
};
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::store::Store;

use super::block_on;
use crate::engine::store_git::durable;
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;

/// The stage of an update, and its two halves: the files still to be placed, and those that were taken away.
pub(super) const UPDATE: &str = "update";
pub(super) const NEW: &str = "new";
const OLD: &str = "old";

/// Keeps a directory of the stage in place while jj removes the directories it emptied.
const STAGE_FILE: &str = ".loom-vcs-stage";

/// The hidden path beside `dir` that loom-vcs uses for `what`.
pub(super) fn beside(dir: &Path, what: &str) -> PathBuf {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    dir.with_file_name(format!(".{name}.loom-vcs-{what}"))
}

/// Moves what an interrupted attempt left at `from` to the first free name beside `near`.
pub(super) fn set_aside(from: &Path, near: &Path) -> Result<()> {
    let free = (0..).map(|n| beside(near, &format!("aside-{n}"))).find(|to| to.symlink_metadata().is_err());
    let to = free.expect("a free name");
    std::fs::rename(from, &to).map_err(Error::io(from.display()))?;
    [from, &to].into_iter().filter_map(Path::parent).try_for_each(durable::sync_dir)
}

/// Makes the empty hidden directory beside `dir` for `what`; one an interrupted attempt left there is set aside.
pub(super) fn stage(dir: &Path, what: &str) -> Result<PathBuf> {
    let stage = beside(dir, what);
    if stage.symlink_metadata().is_ok() {
        set_aside(&stage, dir)?;
    }
    std::fs::create_dir(&stage).map_err(Error::io(stage.display()))?;
    Ok(stage)
}

/// Makes a hidden directory beside `dir` for `what` that no other attempt uses, whether it is running or was cut short.
pub(super) fn stage_of_its_own(dir: &Path, what: &str) -> Result<PathBuf> {
    for n in 0.. {
        let stage = beside(dir, &format!("{what}-{n}"));
        match std::fs::create_dir(&stage) {
            Ok(()) => return Ok(stage),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(Error::io(stage.display())(e)),
        }
    }
    unreachable!("the numbers do not end")
}

/// Makes an empty directory in the stage of an update, for jj to write files in.
pub(super) fn stage_part(stage: &Path, part: &str) -> Result<PathBuf> {
    let part = stage.join(part);
    clear(&part)?;
    std::fs::create_dir_all(&part).map_err(Error::io(part.display()))?;
    std::fs::write(part.join(STAGE_FILE), "").map_err(Error::io(part.display()))?;
    Ok(part)
}

/// Makes a complete stage durable, before anything says that files are moved from it.
pub(super) fn sync_stage(stage: &Path) -> Result<()> {
    durable::sync_tree(stage)?;
    stage.parent().map_or(Ok(()), durable::sync_dir)?;
    // The record that follows is written on the store's disk, and a barrier there does not reach the copy's.
    durable::barrier(stage)
}

/// Removes a stage nobody needs any more.
pub(super) fn clear(stage: &Path) -> Result<()> {
    match std::fs::remove_dir_all(stage) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::io(stage.display())(e)),
        _ => Ok(()),
    }
}

/// Whether an update moved this file. A rename is atomic, so it did exactly when the file left `NEW` or came to `OLD`.
/// A submodule is never moved.
pub(super) fn was_moved(stage: &Path, change: &Difference) -> bool {
    let is_in = |part: &str| {
        let staged = change.path.to_fs_path(&stage.join(part));
        staged.is_ok_and(|staged| staged.symlink_metadata().is_ok())
    };
    if change.after.is_absent() { is_in(OLD) } else { stage.join(NEW).is_dir() && !is_in(NEW) }
}

pub(super) fn is_empty_dir(dir: &Path) -> Result<bool> {
    Ok(std::fs::read_dir(dir).map_err(Error::io(dir.display()))?.next().is_none())
}

/// What tells one state of a file from any other: a write, a replacement or a change of mode alters it.
#[derive(PartialEq, Eq)]
struct Stamp([u64; 8]);

/// The file or symlink at `path`; `None` when there is none, or a directory.
fn stamp(path: &Path) -> Result<Option<Stamp>> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    let meta = match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => return Ok(None),
        Ok(meta) => meta,
        Err(e) if [NotFound, NotADirectory].contains(&e.kind()) => return Ok(None),
        Err(e) => return Err(Error::io(path.display())(e)),
    };
    #[cfg(unix)]
    let stamp = {
        use std::os::unix::fs::MetadataExt as _;
        let times = [meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()].map(|t| t as u64);
        let [mtime, mtime_nsec, ctime, ctime_nsec] = times;
        [meta.dev(), meta.ino(), meta.mode().into(), meta.size(), mtime, mtime_nsec, ctime, ctime_nsec]
    };
    #[cfg(windows)]
    let stamp = {
        use std::os::windows::fs::MetadataExt as _;
        let attributes = meta.file_attributes().into();
        [attributes, meta.file_size(), meta.creation_time(), meta.last_write_time(), 0, 0, 0, 0]
    };
    Ok(Some(Stamp(stamp)))
}

/// One difference between two trees.
pub(super) struct Difference {
    pub path: RepoPathBuf,
    pub before: MergedTreeValue,
    pub after: MergedTreeValue,
}

pub(super) fn differences(from: &MergedTree, to: &MergedTree) -> Result<Vec<Difference>> {
    let mut stream = from.diff_for_file_system(to, &EverythingMatcher);
    let mut out = vec![];
    while let Some(entry) = block_on(stream.next()) {
        let values = entry.values.ctx("comparing two trees")?;
        out.push(Difference { path: entry.path, before: values.before, after: values.after });
    }
    Ok(out)
}

fn is_submodule(value: &MergedTreeValue) -> bool {
    matches!(value.as_normal(), Some(TreeValue::GitSubmodule(_)))
}

fn live(root: &Path, path: &RepoPath) -> Result<PathBuf> {
    path.to_fs_path(root).ctx("a path on disk")
}

/// The conflict with every term that is not a file as an absent one, if such terms cancel each other, so that it
/// stands for the same. jj, given a side typed into it, can then no longer put a file in a link's place.
pub(super) fn files_only(conflict: &MergedTreeValue) -> Option<MergedTreeValue> {
    conflict.to_file_id_merge()?;
    Some(conflict.map(|term| term.clone().filter(|value| matches!(value, TreeValue::File { .. }))))
}

/// What the working copy at `root` has at `path`, read against what may be there: markers are the conflict
/// `expected` is, as far as nobody resolved it, and a submodule's files are its own.
pub(super) fn on_disk(
    root: &Path,
    store: &Arc<Store>,
    path: &RepoPath,
    expected: &MergedTreeValue,
) -> Result<MergedTreeValue> {
    if is_submodule(expected) {
        return Ok(expected.clone());
    }
    let file = live(root, path)?;
    // A directory reached through a symlink is not the working copy's.
    let mut above = file.ancestors().skip(1).take_while(|dir| *dir != root);
    let in_the_copy = above.all(|dir| dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()));
    let meta = match file.symlink_metadata() {
        Ok(meta) if in_the_copy && (meta.is_file() || meta.is_symlink()) => meta,
        _ => return Ok(Merge::absent()),
    };
    if meta.is_symlink() {
        let target = std::fs::read_link(&file).map_err(Error::io(file.display()))?;
        // A target that is not UTF-8 has no form in the store.
        let Some(target) = target.to_str() else { return Ok(Merge::absent()) };
        let id = block_on(store.write_symlink(path, target)).ctx("saving a symlink")?;
        return Ok(Merge::normal(TreeValue::Symlink(id)));
    }
    let text = std::fs::read(&file).map_err(Error::io(file.display()))?;
    let mut id = None;
    if !expected.is_resolved() {
        let labels = ConflictLabels::unlabeled();
        let files = files_only(expected).unwrap_or_else(|| expected.clone());
        let conflict = block_on(materialize_tree_value(store, path, files.clone(), &labels));
        match conflict.ctx("reading a conflict")? {
            MaterializedTreeValue::FileConflict(conflict) => {
                if shows(&conflict, &text) {
                    return Ok(expected.clone());
                }
                let ids = &conflict.unsimplified_ids;
                let sides = block_on(update_from_content(ids, store, path, &text, marker_len(&text)));
                match sides.ctx("reading a conflict from its file")?.into_resolved() {
                    Ok(resolved) => id = resolved,
                    Err(sides) if sides == conflict.unsimplified_ids => return Ok(expected.clone()),
                    Err(sides) => return Ok(files.with_new_file_ids(&sides)),
                }
            }
            _ if is_placeholder(&text) => return Ok(expected.clone()),
            _ => {}
        }
    }
    let id = match id {
        Some(id) => id,
        None => block_on(store.write_file(path, &mut text.as_slice())).ctx("saving a file")?,
    };
    let executable = is_executable(&meta, expected);
    Ok(Merge::normal(TreeValue::File { id, executable, copy_id: CopyId::placeholder() }))
}

/// Whether a conflict's file shows its sides unchanged, in any order: one merge, however its sides are ordered. A file
/// keeps the order its conflict had when it was written, which the stored conflict may have changed since.
fn shows(conflict: &MaterializedFileConflictValue, text: &[u8]) -> bool {
    let Some(hunks) = parse_conflict(text, conflict.contents.num_sides(), marker_len(text)) else { return false };
    let mut sides = vec![vec![]; conflict.contents.as_slice().len()];
    for hunk in &hunks {
        match hunk.as_resolved() {
            Some(same) => sides.iter_mut().for_each(|side| side.extend_from_slice(same)),
            None => sides.iter_mut().zip(hunk.iter()).for_each(|(side, part)| side.extend_from_slice(part)),
        }
    }
    let sides = Merge::from_vec(sides);
    let contents = &conflict.contents;
    sorted(sides.adds().map(Vec::as_slice)) == sorted(contents.adds().map(|side| side.as_slice()))
        && sorted(sides.removes().map(Vec::as_slice)) == sorted(contents.removes().map(|side| side.as_slice()))
}

fn sorted<'a>(texts: impl Iterator<Item = &'a [u8]>) -> Vec<&'a [u8]> {
    let mut texts: Vec<_> = texts.collect();
    texts.sort();
    texts
}

/// How long the markers in a conflict's file are. They were longer than any line like them in the conflict's sides when
/// they were written; a line typed since may have changed that, so the sides cannot tell.
fn marker_len(text: &[u8]) -> usize {
    let opening = |line: &[u8]| {
        let len = line.iter().take_while(|byte| **byte == b'<').count();
        line.get(len).is_none_or(u8::is_ascii_whitespace).then_some(len)
    };
    let lens = text.split(|byte| *byte == b'\n').filter_map(opening);
    lens.filter(|len| *len >= MIN_CONFLICT_MARKER_LEN).max().unwrap_or(usize::MAX)
}

/// Whether `text` is what jj writes for a conflict that is not between files: what each side has, and no content.
fn is_placeholder(text: &[u8]) -> bool {
    let mut lines = text.split(|byte| *byte == b'\n');
    lines.next() == Some(b"Conflict:")
        && lines.all(|line| line.is_empty() || line.starts_with(b"  Removing ") || line.starts_with(b"  Adding "))
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata, _: &MergedTreeValue) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

/// Windows has no such mode, so a file keeps the one it was saved with.
#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata, saved: &MergedTreeValue) -> bool {
    matches!(saved.as_normal(), Some(TreeValue::File { executable: true, .. }))
}

fn in_the_way(path: &RepoPath) -> Error {
    Error::Refused(format!(
        "{0} is in the way: the change has a file there, and the one on disk is ignored, in a nested repository, or \
         a file of the change whose name differs only in case, and then renaming it is enough. Edits are saved; move \
         or rename it and update again",
        path.as_internal_file_string()
    ))
}

/// Refuses an update before it starts while a file that is not saved is where one has to go.
pub(super) fn check_room(root: &Path, moves: &[Difference]) -> Result<()> {
    for Difference { path, .. } in moves.iter().filter(|d| d.before.is_absent()) {
        if stamp(&live(root, path)?)?.is_some() {
            return Err(in_the_way(path));
        }
    }
    Ok(())
}

/// Moves the files of `stage` into the working copy at `root` and removes the ones that go, as `moves` says. A file
/// that does not hold what was saved of it stops this. Only a write in the few system calls between that check and
/// the rename is not seen.
pub(super) fn place(root: &Path, store: &Arc<Store>, stage: &Path, moves: &[Difference]) -> Result<()> {
    let mut touched = BTreeSet::new();
    for change @ Difference { path, before, .. } in moves.iter().filter(|d| d.after.is_absent()) {
        let live = live(root, path)?;
        if is_submodule(before) {
            // Its files are its own; only an empty directory goes.
            let _ = std::fs::remove_dir(&live);
            continue;
        }
        check_saved(root, store, change)?;
        let old = path.to_fs_path(&stage.join(OLD)).ctx("a staged path")?;
        old.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(Error::io(old.display()))?;
        std::fs::rename(&live, &old).map_err(Error::io(live.display()))?;
        // The new name is what says that the file went, so it is flushed with the others.
        touched.extend(old.ancestors().skip(1).take_while(|dir| dir.starts_with(stage)).map(Path::to_path_buf));
        let mut dir = live.parent();
        while let Some(parent) = dir.filter(|d| *d != root && std::fs::remove_dir(d).is_ok()) {
            dir = parent.parent();
        }
        touched.extend(dir.map(Path::to_path_buf));
        kill_point("wc.placed");
    }
    for change @ Difference { path, after, .. } in moves.iter().filter(|d| d.after.is_present()) {
        let live = live(root, path)?;
        make_parents(root, path, &mut touched)?;
        if is_submodule(after) {
            let _ = std::fs::create_dir(&live);
            continue;
        }
        check_saved(root, store, change)?;
        if live.is_dir() && !live.is_symlink() && std::fs::remove_dir(&live).is_err() {
            return Err(in_the_way(path));
        }
        std::fs::rename(path.to_fs_path(&stage.join(NEW)).ctx("a staged path")?, &live)
            .map_err(Error::io(live.display()))?;
        kill_point("wc.placed");
    }
    touched.iter().try_for_each(|dir| durable::sync_dir(dir))?;
    durable::barrier(root)
}

/// Refuses to touch a file that is not the one that was saved.
fn check_saved(root: &Path, store: &Arc<Store>, change: &Difference) -> Result<()> {
    let live = live(root, &change.path)?;
    let found = stamp(&live)?;
    let unexpected = change.before.is_absent() && found.is_some();
    let saved = !unexpected && on_disk(root, store, &change.path, &change.before)? == change.before;
    kill_point("wc.place.before");
    if saved && stamp(&live)? == found {
        return Ok(());
    }
    Err(Error::Refused(format!(
        "{} changed while the working copy was updated, and is left as it is. Nothing is lost; update again when \
         nobody is working in it",
        change.path.as_internal_file_string()
    )))
}

/// Makes the directories `path` is in. They are never reached through a symlink, which could lead out of the working
/// copy.
fn make_parents(root: &Path, path: &RepoPath, touched: &mut BTreeSet<PathBuf>) -> Result<()> {
    let mut dir = root.to_path_buf();
    touched.insert(dir.clone());
    for component in path.parent().unwrap_or(RepoPath::root()).components() {
        dir.push(component.to_fs_name().ctx("a path on disk")?);
        match dir.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(in_the_way(path)),
            Err(_) => std::fs::create_dir(&dir).map_err(Error::io(dir.display()))?,
        }
        touched.insert(dir.clone());
    }
    Ok(())
}
