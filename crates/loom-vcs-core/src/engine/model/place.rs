//! Moving finished files into a working copy.
//!
//! Files are written in a hidden directory beside the working copy and renamed into it, so nobody ever sees half a
//! file there, and a process killed while it writes leaves the working copy as it was.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use futures::StreamExt as _;
use jj_lib::backend::{MergedTreeValue, MergedTreeValueExt as _, TreeValue};
use jj_lib::conflicts::{
    MaterializedTreeValue, choose_materialized_conflict_marker_len, materialize_tree_value, update_from_content,
};
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};

use super::block_on;
use crate::engine::store_git::durable;
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;

/// Keeps the hidden directory in place while jj removes the directories it emptied.
const STAGE_FILE: &str = ".loom-stage";

/// The hidden path beside `dir` that loom vcs uses for `what`.
pub(super) fn beside(dir: &Path, what: &str) -> PathBuf {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    dir.with_file_name(format!(".{name}.loom-{what}"))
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

/// Like `stage`, for files that will be moved one by one with `Update::place`.
pub(super) fn stage_update(dir: &Path) -> Result<PathBuf> {
    let stage = stage(dir, "update")?;
    std::fs::write(stage.join(STAGE_FILE), "").map_err(Error::io(stage.display()))?;
    Ok(stage)
}

pub(super) fn is_empty_dir(dir: &Path) -> Result<bool> {
    Ok(std::fs::read_dir(dir).map_err(Error::io(dir.display()))?.next().is_none())
}

/// What tells one state of a file from any other: a write, a replacement or a change of mode alters it.
#[derive(Clone, PartialEq, Eq)]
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
struct Difference {
    path: RepoPathBuf,
    before: MergedTreeValue,
    after: MergedTreeValue,
}

fn differences(from: &MergedTree, to: &MergedTree) -> Result<Vec<Difference>> {
    let mut stream = from.diff_for_file_system(to, &EverythingMatcher);
    let mut out = vec![];
    while let Some(entry) = block_on(stream.next()) {
        let values = entry.values.ctx("comparing two trees")?;
        out.push(Difference { path: entry.path, before: values.before, after: values.after });
    }
    Ok(out)
}

fn is_dir_or_absent(value: &MergedTreeValue) -> bool {
    value.is_absent() || value.is_tree()
}

fn is_submodule(value: &MergedTreeValue) -> bool {
    matches!(value.as_normal(), Some(TreeValue::GitSubmodule(_)))
}

fn in_the_way(path: &RepoPath) -> Error {
    Error::Refused(format!(
        "{0} is in the way: the change has a file there, and the one on disk is not part of it (it is ignored, in a \
         nested repository, or its name differs only in case). Edits are saved; move it away and snapshot again",
        path.as_internal_file_string()
    ))
}

/// An update of a working copy's files to a change that moved, and how the files it may replace looked *before* the
/// snapshot that saved them: a file that still looks the same was saved as it is.
pub(super) struct Update<'a> {
    root: &'a Path,
    moved: Vec<Difference>,
    seen: HashMap<RepoPathBuf, Option<Stamp>>,
}

impl<'a> Update<'a> {
    /// To be called before the snapshot. `base` is the change as the working copy last had it, `current` as it is.
    pub(super) fn prepare(root: &'a Path, base: &MergedTree, current: &MergedTree) -> Result<Self> {
        let moved = differences(base, current)?;
        let mut paths: Vec<_> = moved.iter().map(|d| d.path.clone()).collect();
        // A conflict whose sides were only named anew is written again too.
        let mut conflicts = current.conflicts();
        while let Some((path, _)) = block_on(conflicts.next()) {
            paths.push(path);
        }
        let mut seen = HashMap::new();
        for path in paths {
            let found = stamp(&path.to_fs_path(root).ctx("a path on disk")?)?;
            seen.insert(path, found);
        }
        Ok(Self { root, moved, seen })
    }

    /// The snapshot without what an update that was cut short had already done. A file it wrote reads back as the one
    /// in the change, but two things would look like edits nobody made: a conflict, whose file is full of markers, and
    /// a removal that makes room for a directory or comes from one.
    pub(super) fn edits_only(&self, disk: &MergedTree, current: &MergedTree) -> Result<MergedTree> {
        let mut builder = MergedTreeBuilder::new(disk.clone());
        let on_disk = |path: &RepoPath| block_on(disk.path_value(path)).ctx("reading a path");
        for Difference { path, before, after } in &self.moved {
            let found = on_disk(path)?;
            let done = if after.is_absent() {
                let mut above = path.ancestors().skip(1).filter(|dir| !dir.is_root());
                found.is_absent() && above.try_fold(true, |free, dir| Ok(free && is_dir_or_absent(&on_disk(dir)?)))?
            } else {
                let is_file = matches!(found.as_resolved(), Some(Some(TreeValue::File { .. })));
                is_file && !after.is_resolved() && self.is_written_conflict(path, after, current)?
            };
            if done {
                // A conflict of another shape than the snapshot's tree cannot be put in it. It then counts as an edit,
                // which adds sides to the conflict and loses nothing.
                let _ = builder.set_or_remove_merge(path.clone(), before.clone());
            }
        }
        block_on(builder.write_tree()).ctx("writing a tree")
    }

    /// Whether the file at `path` is the conflict `value` as it is written to disk, untouched.
    fn is_written_conflict(&self, path: &RepoPath, value: &MergedTreeValue, current: &MergedTree) -> Result<bool> {
        let store = current.store();
        let written = block_on(materialize_tree_value(store, path, value.clone(), current.labels()));
        let MaterializedTreeValue::FileConflict(conflict) = written.ctx("reading a conflict")? else {
            return Ok(false);
        };
        let file = path.to_fs_path(self.root).ctx("a path on disk")?;
        let text = std::fs::read(&file).map_err(Error::io(file.display()))?;
        let marker_len = choose_materialized_conflict_marker_len(&conflict.contents);
        let ids = &conflict.unsimplified_ids;
        let read_back = block_on(update_from_content(ids, store, path, &text, marker_len));
        Ok(&read_back.ctx("reading a conflict from its file")? == ids)
    }

    /// Refuses the update while a file the snapshot did not save is where one has to go.
    pub(super) fn check_room(&self, disk: &MergedTree, target: &MergedTree) -> Result<()> {
        for Difference { path, before, .. } in differences(disk, target)? {
            if before.is_absent() && matches!(self.seen.get(&path), Some(Some(_))) {
                return Err(in_the_way(&path));
            }
        }
        Ok(())
    }

    /// Moves the files of `stage`, written to turn `disk` into `target`, into the working copy and removes what
    /// `target` no longer has. Stops at the first file that changed since `prepare`, and returns it.
    pub(super) fn place(&self, stage: &Path, disk: &MergedTree, target: &MergedTree) -> Result<Option<String>> {
        durable::sync_tree(stage)?;
        let mut touched = BTreeSet::new();
        let differences = differences(disk, target)?;
        for Difference { path, before, .. } in differences.iter().filter(|d| d.after.is_absent()) {
            let live = path.to_fs_path(self.root).ctx("a path on disk")?;
            if is_submodule(before) {
                // Its files are its own; only an empty directory goes.
                let _ = std::fs::remove_dir(&live);
                continue;
            }
            kill_point("wc.place.before");
            if self.changed(path, &live)? {
                return Ok(Some(path.as_internal_file_string().to_string()));
            }
            if self.seen.get(path).is_some_and(|seen| seen.is_some()) {
                std::fs::remove_file(&live).map_err(Error::io(live.display()))?;
            }
            let mut dir = live.parent();
            while let Some(parent) = dir.filter(|d| *d != self.root && std::fs::remove_dir(d).is_ok()) {
                dir = parent.parent();
            }
            touched.extend(dir.map(Path::to_path_buf));
            kill_point("wc.placed");
        }
        let mut staged = vec![];
        list_files(stage, &mut staged)?;
        for file in &staged {
            let path = RepoPathBuf::from_relative_path(file.strip_prefix(stage).expect("a staged file"))
                .ctx("a staged file's path")?;
            let live = path.to_fs_path(self.root).ctx("a path on disk")?;
            self.make_parents(&path, &mut touched)?;
            kill_point("wc.place.before");
            if self.changed(&path, &live)? {
                return Ok(Some(path.as_internal_file_string().to_string()));
            }
            if live.is_dir() && !live.is_symlink() && std::fs::remove_dir(&live).is_err() {
                return Err(in_the_way(&path));
            }
            std::fs::rename(file, &live).map_err(Error::io(live.display()))?;
            kill_point("wc.placed");
        }
        for Difference { path, .. } in differences.iter().filter(|d| is_submodule(&d.after)) {
            self.make_parents(path, &mut touched)?;
            let _ = std::fs::create_dir(path.to_fs_path(self.root).ctx("a path on disk")?);
        }
        touched.iter().try_for_each(|dir| durable::sync_dir(dir))?;
        Ok(None)
    }

    fn changed(&self, path: &RepoPath, live: &Path) -> Result<bool> {
        Ok(stamp(live)? != self.seen.get(path).cloned().flatten())
    }

    /// Makes the directories `path` is in. They are never reached through a symlink, which could lead out of the
    /// working copy.
    fn make_parents(&self, path: &RepoPath, touched: &mut BTreeSet<PathBuf>) -> Result<()> {
        let mut dir = self.root.to_path_buf();
        touched.insert(dir.clone());
        let parent = path.parent().unwrap_or(RepoPath::root());
        for component in parent.components() {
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
}

/// The files and symlinks under `dir`, without the one that keeps a stage in place.
fn list_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).map_err(Error::io(dir.display()))? {
        let entry = entry.map_err(Error::io(dir.display()))?;
        if entry.file_type().map_err(Error::io(entry.path().display()))?.is_dir() {
            list_files(&entry.path(), out)?;
        } else if entry.file_name() != STAGE_FILE {
            out.push(entry.path());
        }
    }
    Ok(())
}
