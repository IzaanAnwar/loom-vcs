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
use jj_lib::repo::{ReadonlyRepo, Repo as _};
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::settings::SignBehavior;
use jj_lib::transaction::UnpublishedOperation;
use jj_lib::working_copy::SnapshotOptions;

use super::place::{self, Difference, differences, files_only, on_disk};
use super::{Provenance, Repo, Rev, SnapshotOutcome, Writer, block_on, nested, restack, write_unique};
use crate::engine::store_git::durable;
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;

/// In the state directory while an update moves files: the commit it moves them to. Together with the stage it says
/// which files were moved, so a stopped update is never guessed at from what they hold. If somebody deletes the stage
/// of a stopped update, its files count as not moved: they then read as edits, so a change they undo can come back and
/// markers can be saved as text.
const UPDATING_FILE: &str = "loom-vcs-updating";

/// In the state directory while a save is published: the state before it, named after the operation that publishes it.
const STATE_BEFORE: &str = "tree_state.before-";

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
        let target = change.tree();
        let moves = differences(files.current_tree(), &target)?;
        place::check_room(&root, &moves)?;
        let stage = place::beside(&root, place::UPDATE);
        place::clear(&stage)?;
        let mut files = self.write_files(&state, &place::stage_part(&stage, place::NEW)?, &target)?;
        place::sync_stage(&stage)?;
        durable::write_atomic(&state.join(UPDATING_FILE), change.id().hex().as_bytes())?;
        place::place(&root, self.loader.store(), &stage, &moves)?;
        self.save_state(&mut files, &state)?;
        end_update(&root, &state)?;
        outcome.updated_files = true;
        Ok(outcome)
    }

    /// Takes the files an unfinished update moved into the last saved tree.
    fn settle_update(&self, root: &Path, state: &Path) -> Result<()> {
        let updating = state.join(UPDATING_FILE);
        let target = match std::fs::read_to_string(&updating) {
            Ok(id) => self.resolve(self.head()?.as_ref(), &Rev::Commit(&id))?.tree(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::io(updating.display())(e)),
        };
        let saved = self.files(state, root)?.current_tree().clone();
        let stage = place::beside(root, place::UPDATE);
        let mut moved = differences(&saved, &target)?;
        moved.retain(|change| place::was_moved(&stage, change));
        if !moved.is_empty() {
            // What was removed has no value to take from the target, where a side of a conflict may still hold it.
            let (removed, placed): (Vec<_>, Vec<_>) = moved.into_iter().partition(|change| change.after.is_absent());
            let rest = with_values(&saved, removed.into_iter().map(|change| (change.path, change.after)).collect())?;
            let placed: Vec<_> = placed.into_iter().map(|change| change.path).collect();
            let mut files = self.files(state, root)?;
            block_on(files.reset(&replace(&rest, &target, &target, &placed)?)).ctx("taking in what was moved")?;
            self.save_state(&mut files, state)?;
        }
        end_update(root, state)
    }

    /// Ends a save that stopped before it removed the state it began from. If its operation was never published, that
    /// is still the state.
    fn settle_save(&self, state: &Path) -> Result<()> {
        for entry in std::fs::read_dir(state).map_err(Error::io(state.display()))? {
            let entry = entry.map_err(Error::io(state.display()))?;
            let name = entry.file_name();
            let Some(operation) = name.to_str().and_then(|name| name.strip_prefix(STATE_BEFORE)) else { continue };
            let before = entry.path();
            if !self.is_in_log(self.head()?.as_ref(), operation)? {
                // This does nothing when both names are still the same file, so the name is removed either way.
                std::fs::rename(&before, state.join("tree_state")).map_err(Error::io(before.display()))?;
            }
            forget(&before)?;
        }
        Ok(())
    }

    /// Writes the files in which `target` differs from the state in `state` to the directory `at`. What jj keeps of
    /// each (its time, size and conflict markers) still holds when the file is moved.
    pub(super) fn write_files(&self, state: &Path, at: &Path, target: &MergedTree) -> Result<TreeState> {
        let mut files = self.files(state, at)?;
        kill_point("wc.check_out.before");
        let stats = block_on(files.check_out(target)).ctx("writing the working copy's files")?;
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
        self.settle_save(&state)?;
        self.settle_update(&root, &state)?;
        let mut files = self.files(&state, &root)?;
        let base = files.current_tree().clone();
        let changed = read_files(&root, &mut files)?;
        let disk = files.current_tree().clone();
        let nested = nested::find(&root, &disk)?;
        kill_point("wc.snapshot.after");

        let writer = self.write(provenance)?;
        let current = self.resolve(&writer.head, &Rev::WorkingCopy(name))?;
        let tree = carry_edits(&current.tree(), base, &disk)?;
        let mut tx = writer.head.start_transaction();
        let mut change = current.clone();
        if tree.tree_ids() != current.tree().tree_ids() {
            // Never signed: signing happens when a change is sealed.
            let builder = block_on(tx.repo_mut().rewrite_commit(&current))
                .set_tree(tree)
                .set_sign_behavior(SignBehavior::Drop)
                .detach();
            change = block_on(write_unique(tx.repo_mut(), builder)).ctx("writing the snapshot")?;
            // Nor are descendants restacked onto it: saving never waits on a signing key.
            block_on(restack(tx.repo_mut(), vec![current.id().clone()], |_| SignBehavior::Drop))
                .ctx("restacking descendants")?;
        }
        self.back_up_nested(&mut tx, name, &change, &nested)?;
        let mut operation = None;
        if tx.repo().has_changes() {
            tx.set_is_snapshot(true);
            tx.set_workspace_name(name.as_ref());
            operation = Some(writer.write_operation(tx, &format!("snapshot working copy {name}"))?);
        }
        let op_id = operation.as_ref().map(|operation| operation.operation().id().hex());
        self.save_and_publish(writer, operation, changed.then_some(&mut files), &state)?;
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

    /// Saves the state `files` hold, if any, and publishes `operation`, if any, as one. Until the operation is out, the state
    /// before it stays under a second name: a process that dies in between leaves a state naming edits that are nowhere,
    /// and the next save puts the earlier one back (`settle_save`).
    fn save_and_publish(
        &self,
        writer: Writer<'_>,
        operation: Option<UnpublishedOperation>,
        files: Option<&mut TreeState>,
        state: &Path,
    ) -> Result<()> {
        match (operation, files) {
            (Some(operation), Some(files)) => {
                let before = state.join(format!("{STATE_BEFORE}{}", operation.operation().id().hex()));
                std::fs::hard_link(state.join("tree_state"), &before).map_err(Error::io(before.display()))?;
                durable::sync_dir(state)?;
                durable::order(state)?;
                self.save_state(files, state)?;
                writer.publish(operation)?;
                forget(&before)
            }
            (Some(operation), None) => writer.publish(operation).map(drop),
            (None, Some(files)) => self.save_state(files, state),
            (None, None) => Ok(()),
        }
    }

    /// Refuses a change that is on no disk as it is now: the store put it together, and nobody could try it. Asked of
    /// the copies that edit it or the change `new_change` started on it. A change further down a stack is not asked
    /// about: its copy may be gone for good, and the push would then be refused for ever.
    pub(in crate::engine) fn check_on_disk(&self, repo: &ReadonlyRepo, change: &Commit) -> Result<()> {
        let mut behind = vec![];
        for (name, id) in repo.view().wc_commit_ids() {
            let edited = repo.store().get_commit(id).ctx("reading a working copy's change")?;
            if id == change.id() || edited.parent_ids().contains(change.id()) {
                let state = self.wc_state_path(name.as_str())?;
                if self.files(&state, &state)?.current_tree().tree_ids() == edited.tree().tree_ids() {
                    return Ok(());
                }
                behind.push(name.as_str());
            }
        }
        if behind.is_empty() {
            return Ok(());
        }
        Err(Error::Refused(format!(
            "The change has moved since the files of working copy {} were brought up to date, so nobody has tried it \
             as it is now. Run `loom-vcs update` there, then push",
            behind.join(", ")
        )))
    }

    /// Makes the state durable, after the files it names and before anything that relies on it is removed. Nothing else
    /// puts those files into the store when there was nothing to publish.
    pub(super) fn save_state(&self, files: &mut TreeState, state: &Path) -> Result<()> {
        self.git_store().settle()?;
        kill_point("wc.finish.before");
        files.save().ctx("saving the working copy's state")?;
        durable::sync_dir(state)?;
        durable::order(state)
    }
}

/// The change `current` with the edits that make `disk` differ from `base`, the files as last saved.
fn carry_edits(current: &MergedTree, base: MergedTree, disk: &MergedTree) -> Result<MergedTree> {
    if disk.tree_ids() == base.tree_ids() {
        return Ok(current.clone());
    }
    if current.tree_ids() == base.tree_ids() {
        return Ok(disk.clone());
    }
    let sides = vec![
        (current.clone(), "current".to_string()),
        (base, "last snapshot".to_string()),
        (disk.clone(), "unsaved edits".to_string()),
    ];
    block_on(MergedTree::merge(Merge::from_vec(sides))).ctx("carrying edits onto the moved change")
}

/// Reads what is on disk into `files`. Returns whether anything is to be saved.
fn read_files(root: &Path, files: &mut TreeState) -> Result<bool> {
    let base = files.current_tree().clone();
    let mut conflicts = vec![];
    let mut stream = base.conflicts();
    while let Some((path, conflict)) = block_on(stream.next()) {
        conflicts.push((path, conflict.ctx("reading a conflict")?));
    }
    let mut changed = record_conflicts_jj_misreads(root, files, &base, &conflicts)?;
    let options = SnapshotOptions {
        base_ignores: GitIgnoreFile::empty(),
        progress: None,
        start_tracking_matcher: &EverythingMatcher,
        force_tracking_matcher: &NothingMatcher,
        max_new_file_size: u64::MAX,
    };
    changed |= block_on(files.snapshot(&options)).ctx("reading the working copy's files")?.0;
    changed |= correct_what_jj_misread(root, files, &base, conflicts)?;
    Ok(changed)
}

/// jj keeps a conflict that is not between files whatever is typed over it, and one in a directory that became a
/// file; and it fails on a side typed into one between files that also has other terms. It is told first what is there
/// instead. Returns whether it was told anything.
fn record_conflicts_jj_misreads(
    root: &Path,
    files: &mut TreeState,
    base: &MergedTree,
    conflicts: &[(RepoPathBuf, MergedTreeValue)],
) -> Result<bool> {
    let mut gone = vec![];
    for (path, conflict) in conflicts {
        let found = on_disk(root, base.store(), path, conflict)?;
        if found.is_absent() || (found != *conflict && files_only(conflict).as_ref() != Some(conflict)) {
            gone.push((path.clone(), found));
        }
    }
    if gone.is_empty() {
        return Ok(false);
    }
    block_on(files.reset(&with_values(base, gone)?)).ctx("recording what is on disk")?;
    Ok(true)
}

/// jj forgets how long a conflict's markers are when another conflict goes, and counts tracked files in a directory
/// that became a repository as deleted. At those paths, and at every conflict of `base`, what `on_disk` reads is what
/// is there. Returns whether jj had read anything else.
fn correct_what_jj_misread(
    root: &Path,
    files: &mut TreeState,
    base: &MergedTree,
    mut paths: Vec<(RepoPathBuf, MergedTreeValue)>,
) -> Result<bool> {
    let read = files.current_tree().clone();
    for Difference { path, before, .. } in differences(base, &read)?.into_iter().filter(|d| d.after.is_absent()) {
        if nested::is_in_repo(root, &path)? {
            paths.push((path, before));
        }
    }
    let mut misread = vec![];
    for (path, before) in paths {
        let found = on_disk(root, base.store(), &path, &before)?;
        let by_jj = block_on(read.path_value(&path)).ctx("reading a path")?;
        let is_same = if by_jj.is_tree() { found.is_absent() } else { found.simplify() == by_jj.simplify() };
        if !is_same {
            misread.push((path, found));
        }
    }
    if misread.is_empty() {
        return Ok(false);
    }
    let paths: Vec<_> = misread.iter().map(|(path, _)| path.clone()).collect();
    let disk = replace(&read, base, &with_values(base, misread)?, &paths)?;
    block_on(files.reset(&disk)).ctx("recording what is on disk")?;
    Ok(true)
}

/// `tree` with other values at some paths. They are its own or derived from them: a conflict has as many sides as the
/// tree it is in.
fn with_values(tree: &MergedTree, values: Vec<(RepoPathBuf, MergedTreeValue)>) -> Result<MergedTree> {
    let mut builder = MergedTreeBuilder::new(tree.clone());
    for (path, value) in values {
        builder.set_or_remove_merge(path, value).ctx("writing a conflict")?;
    }
    block_on(builder.write_tree()).ctx("writing a tree")
}

/// `tree` with what `to` has at `paths`. Everywhere else `to` is the same as `like`.
fn replace(tree: &MergedTree, like: &MergedTree, to: &MergedTree, paths: &[RepoPathBuf]) -> Result<MergedTree> {
    let without = |tree| with_values(tree, paths.iter().map(|path| (path.clone(), Merge::absent())).collect());
    // `to` comes first, so its conflicts keep the order of their sides and their files need not be written again.
    let sides = [to.clone(), without(like)?, without(tree)?].map(|tree| (tree, String::new()));
    block_on(MergedTree::merge(Merge::from_vec(sides.to_vec()))).ctx("writing a tree")
}

/// Removes the record of an update whose files are in the saved state, and its stage.
fn end_update(root: &Path, state: &Path) -> Result<()> {
    forget(&state.join(UPDATING_FILE))?;
    // The record must be gone for good before any part of the stage is: a stage missing some files under a record
    // that is still there would count them as moved.
    durable::barrier(state)?;
    kill_point("wc.updated");
    place::clear(&place::beside(root, place::UPDATE))
}

/// Removes a file for good, if it is there.
fn forget(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::io(path.display())(e)),
        _ => durable::sync_dir(path.parent().expect("a file in a directory")),
    }
}
