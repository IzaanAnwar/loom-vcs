//! What happens to a working copy's files: `snapshot` saves them and never touches one, `update` is the only
//! operation that writes them.
//!
//! The state of a working copy is in the store (`<store>/wc/<name>`), never in its tree, where an agent could point
//! the engine elsewhere. It holds what was on disk when the files were last saved, so an edit is whatever differs from
//! that, wherever the change has gone meanwhile. jj reads and writes it; a `.git` or `.jj` in the tree is never read.

use std::path::{Path, PathBuf};

use futures::StreamExt as _;
use jj_lib::backend::{MergedTreeValue, MergedTreeValueExt as _};
use jj_lib::commit::Commit;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::local_working_copy::{TreeState, TreeStateSettings};
use jj_lib::matchers::{EverythingMatcher, NothingMatcher};
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::working_copy::SnapshotOptions;

use super::place::{self, Difference, differences, on_disk};
use super::{Provenance, Repo, Rev, SnapshotOutcome, block_on, nested, write_unique};
use crate::engine::store_git::durable;
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;

/// In the state directory while files are being updated: the commit they are updated to. What is on disk is then
/// partly the last saved files and partly this commit's.
const UPDATING_FILE: &str = "loom-wc-updating";

/// A working copy whose files were just saved.
struct Saved {
    outcome: SnapshotOutcome,
    root: PathBuf,
    state: PathBuf,
    files: TreeState,
    change: Commit,
}

impl Repo {
    /// The state in `state` of files at `at`. A state that does not exist yet is the empty directory's.
    pub(super) fn files(&self, state: &Path, at: &Path) -> Result<TreeState> {
        let settings = TreeStateSettings::try_from_user_settings(&self.settings).ctx("reading the settings")?;
        TreeState::load(self.loader.store().clone(), at.to_path_buf(), state.to_path_buf(), &settings)
            .ctx("loading the working copy's state")
    }

    /// Saves the working copy's files into its change, wherever the change is now. No file is written, moved or
    /// removed: when the change holds something else than the files, the outcome says that they are behind.
    pub fn snapshot(&self, name: &str, path: &Path, provenance: &Provenance) -> Result<SnapshotOutcome> {
        let _lock = self.lock_wc(name)?;
        Ok(self.save(name, path, provenance)?.outcome)
    }

    /// Saves the working copy's files, then makes them those of its change. Only for a moment when nobody is working
    /// in it. A file that is not saved stops the update and is left alone; what was updated until then counts as
    /// the update's, not as an edit, and the next update goes on from there.
    pub fn update(&self, name: &str, path: &Path, provenance: &Provenance) -> Result<SnapshotOutcome> {
        let _lock = self.lock_wc(name)?;
        let Saved { mut outcome, root, state, files, change } = self.save(name, path, provenance)?;
        if outcome.behind.take().is_none() {
            return Ok(outcome);
        }
        let moves = differences(files.current_tree(), &change.tree())?;
        place::check_room(&root, &moves)?;
        let updating = state.join(UPDATING_FILE);
        durable::write_atomic(&updating, change.id().hex().as_bytes())?;
        let stage = place::stage_update(&root)?;
        let placed = self.write_files(&state, &stage, &change).and_then(|files| {
            place::place(&root, self.loader.store(), &stage, &moves)?;
            Ok(files)
        });
        std::fs::remove_dir_all(&stage).map_err(Error::io(stage.display()))?;
        save_state(&mut placed?, &state)?;
        std::fs::remove_file(&updating).map_err(Error::io(updating.display()))?;
        outcome.updated_files = true;
        Ok(outcome)
    }

    /// Writes the files in which `change` differs from the state in `state` to the directory `at`. What jj keeps of
    /// each (its time, size and conflict markers) still holds when the file is moved.
    pub(super) fn write_files(&self, state: &Path, at: &Path, change: &Commit) -> Result<TreeState> {
        let mut files = self.files(state, at)?;
        kill_point("wc.check_out.before");
        let stats = block_on(files.check_out(&change.tree())).ctx("writing the working copy's files")?;
        if stats.skipped_files > 0 {
            return Err(Error::Refused(format!(
                "{} of the change's files cannot be written: this file system does not tell their names from others \
                 in it",
                stats.skipped_files
            )));
        }
        kill_point("wc.check_out.after");
        Ok(files)
    }

    fn save(&self, name: &str, path: &Path, provenance: &Provenance) -> Result<Saved> {
        let state = self.wc_state_path(name)?;
        let root = Self::check_wc_path(name, &state, path)?;
        let mut files = self.files(&state, &root)?;
        let updating = state.join(UPDATING_FILE);
        let placing = match std::fs::read_to_string(&updating) {
            Ok(id) => Some(self.resolve(self.head()?.as_ref(), &Rev::Commit(&id))?.tree()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io(updating.display())(e)),
        };
        let (base, changed) = read_files(&root, &mut files, placing.as_ref())?;
        let disk = files.current_tree().clone();
        let nested = nested::find(&root, &disk)?;
        kill_point("wc.snapshot.after");

        let writer = self.write(provenance)?;
        let current = self.resolve(&writer.head, &Rev::WorkingCopy(name))?;
        let tree = if disk.tree_ids() == base.tree_ids() {
            current.tree()
        } else if current.tree().tree_ids() == base.tree_ids() {
            disk.clone()
        } else {
            let sides = vec![
                (current.tree(), "current".to_string()),
                (base, "last snapshot".to_string()),
                (disk.clone(), "unsaved edits".to_string()),
            ];
            block_on(MergedTree::merge(Merge::from_vec(sides))).ctx("carrying edits onto the moved change")?
        };
        let mut tx = writer.head.start_transaction();
        let mut change = current.clone();
        if tree.tree_ids() != current.tree().tree_ids() {
            let builder = block_on(tx.repo_mut().rewrite_commit(&current)).set_tree(tree).detach();
            change = block_on(write_unique(tx.repo_mut(), builder)).ctx("writing the snapshot")?;
        }
        self.back_up_nested(&mut tx, name, &change, &nested)?;
        let mut op_id = None;
        if tx.repo().has_changes() {
            tx.set_is_snapshot(true);
            tx.set_workspace_name(name.as_ref());
            op_id = Some(writer.commit(tx, &format!("snapshot working copy {name}"))?.op_id().hex());
        }

        if changed {
            save_state(&mut files, &state)?;
        }
        if placing.is_some() {
            std::fs::remove_file(&updating).map_err(Error::io(updating.display()))?;
        }
        let behind = (change.tree().tree_ids() != disk.tree_ids()).then(|| {
            format!(
                "The change of working copy {name} has moved and its files are still the old ones. Between two turns, \
                 run `loom-vcs update` to bring them up to date"
            )
        });
        let outcome = SnapshotOutcome {
            op_id,
            change: self.info(&change)?,
            behind,
            updated_files: false,
            nested_repos: nested.dirs,
        };
        Ok(Saved { outcome, root, state, files, change })
    }
}

/// Makes the state durable before anything that relies on it is removed.
pub(super) fn save_state(files: &mut TreeState, state: &Path) -> Result<()> {
    kill_point("wc.finish.before");
    files.save().ctx("saving the working copy's state")?;
    durable::sync_dir(state)
}

/// Reads what is on disk at `root` into `files`. Returns what an edit is a difference to (the files as last saved, or
/// as the update to `placing` that was cut short left them), and whether the state has to be saved.
fn read_files(root: &Path, files: &mut TreeState, placing: Option<&MergedTree>) -> Result<(MergedTree, bool)> {
    let mut base = files.current_tree().clone();
    let options = SnapshotOptions {
        base_ignores: GitIgnoreFile::empty(),
        progress: None,
        start_tracking_matcher: &EverythingMatcher,
        force_tracking_matcher: &NothingMatcher,
        max_new_file_size: u64::MAX,
    };
    let (changed, _) = block_on(files.snapshot(&options)).ctx("reading the working copy's files")?;
    let read = files.current_tree().clone();

    // jj counts tracked files in a directory that became a repository as deleted, and does not read what was typed
    // over a conflict that is not between files.
    let mut unread = vec![];
    for Difference { path, before, .. } in differences(&base, &read)?.into_iter().filter(|d| d.after.is_absent()) {
        if nested::is_in_repo(root, &path)? {
            unread.push((path, before));
        }
    }
    let mut conflicts = base.conflicts();
    while let Some((path, conflict)) = block_on(conflicts.next()) {
        let conflict = conflict.ctx("reading a conflict")?;
        if conflict.to_file_id_merge().is_none() {
            unread.push((path, conflict));
        }
    }
    let mut missed = vec![];
    for (path, before) in unread {
        let found = on_disk(root, base.store(), &path, &before)?;
        if found != value_at(&read, &path)? {
            missed.push((path, found));
        }
    }
    let mut disk = replace(&read, &base, missed)?;

    if let Some(placing) = placing {
        let (mut given, mut found) = (vec![], vec![]);
        for Difference { path, after, .. } in differences(&base, placing)? {
            let now = on_disk(root, base.store(), &path, &after)?;
            // Markers that read as a conflict only where the update wrote it are that conflict, edited since.
            if now == after || (!now.is_resolved() && value_at(&disk, &path)?.is_resolved()) {
                given.push((path.clone(), after));
                found.push((path, now));
            }
        }
        base = replace(&base, placing, given)?;
        disk = replace(&disk, placing, found)?;
    }
    if disk.tree_ids_and_labels() != read.tree_ids_and_labels() {
        block_on(files.reset(&disk)).ctx("recording what is on disk")?;
    }
    Ok((base, changed || placing.is_some()))
}

fn value_at(tree: &MergedTree, path: &RepoPath) -> Result<MergedTreeValue> {
    block_on(tree.path_value(path)).ctx("reading a path")
}

/// `tree` with other values at some paths. They are values of `shape` or derived from them: a conflict has as many
/// sides as the tree it is in, so it cannot simply be put in another one.
fn replace(tree: &MergedTree, shape: &MergedTree, values: Vec<(RepoPathBuf, MergedTreeValue)>) -> Result<MergedTree> {
    if values.is_empty() {
        return Ok(tree.clone());
    }
    let without = |tree: &MergedTree| {
        let mut builder = MergedTreeBuilder::new(tree.clone());
        values.iter().for_each(|(path, _)| builder.set_or_remove(path.clone(), None));
        block_on(builder.write_tree()).ctx("writing a tree")
    };
    let (rest, removed) = (without(tree)?, without(shape)?);
    let mut builder = MergedTreeBuilder::new(shape.clone());
    for (path, value) in values {
        builder.set_or_remove_merge(path, value).ctx("writing a conflict")?;
    }
    let added = block_on(builder.write_tree()).ctx("writing a tree")?;
    let sides = [rest, removed, added].map(|tree| (tree, String::new()));
    block_on(MergedTree::merge(Merge::from_vec(sides.to_vec()))).ctx("writing a tree")
}
