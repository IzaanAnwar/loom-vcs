//! loom vcs's working copy: jj's local working copy, with its state kept in the store and nothing in the tree.
//!
//! jj keeps a working copy's state in `<tree>/.jj`. An agent can write anything in its tree, so a pointer there could
//! redirect the engine. loom vcs keeps the state under the store instead (`<store>/wc/<name>`), refuses a state path
//! inside the tree, and never writes a `.jj` or `.git` entry into the tree. A `.git` the agent makes itself is never
//! read and never snapshotted (jj skips both names), and does not stop snapshots of everything else.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use jj_lib::commit::Commit;
use jj_lib::local_working_copy::LocalWorkingCopy;
use jj_lib::merged_tree::MergedTree;
use jj_lib::op_store::OperationId;
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store as JjStore;
use jj_lib::working_copy::{
    CheckoutError, CheckoutStats, LockedWorkingCopy, ResetError, SnapshotError, SnapshotOptions, SnapshotStats,
    WorkingCopy, WorkingCopyFactory, WorkingCopyStateError,
};

use crate::fault::kill_point;

pub(crate) struct LoomWorkingCopy {
    inner: LocalWorkingCopy,
}

impl LoomWorkingCopy {
    pub(crate) const NAME: &'static str = "loom";
}

fn state_error(message: String) -> WorkingCopyStateError {
    WorkingCopyStateError { message: message.clone(), err: message.into() }
}

/// Refuses a working copy whose state would live inside its own tree.
fn check_layout(working_copy_path: &Path, state_path: &Path) -> Result<(), WorkingCopyStateError> {
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if canonical(state_path).starts_with(canonical(working_copy_path)) {
        return Err(state_error(format!(
            "working copy state {} is inside the working copy {}",
            state_path.display(),
            working_copy_path.display()
        )));
    }
    Ok(())
}

#[async_trait(?Send)]
impl WorkingCopy for LoomWorkingCopy {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn workspace_name(&self) -> &WorkspaceName {
        self.inner.workspace_name()
    }

    fn operation_id(&self) -> &OperationId {
        self.inner.operation_id()
    }

    fn tree(&self) -> Result<&MergedTree, WorkingCopyStateError> {
        self.inner.tree()
    }

    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        self.inner.sparse_patterns()
    }

    async fn start_mutation(&self) -> Result<Box<dyn LockedWorkingCopy>, WorkingCopyStateError> {
        Ok(Box::new(LockedLoomWorkingCopy { inner: self.inner.start_mutation().await? }))
    }
}

pub(crate) struct LockedLoomWorkingCopy {
    inner: Box<dyn LockedWorkingCopy>,
}

#[async_trait]
impl LockedWorkingCopy for LockedLoomWorkingCopy {
    fn old_operation_id(&self) -> &OperationId {
        self.inner.old_operation_id()
    }

    fn old_tree(&self) -> &MergedTree {
        self.inner.old_tree()
    }

    async fn snapshot(&mut self, options: &SnapshotOptions) -> Result<(MergedTree, SnapshotStats), SnapshotError> {
        self.inner.snapshot(options).await
    }

    async fn check_out(&mut self, commit: &Commit) -> Result<CheckoutStats, CheckoutError> {
        kill_point("wc.check_out.before");
        let stats = self.inner.check_out(commit).await?;
        kill_point("wc.check_out.after");
        Ok(stats)
    }

    fn rename_workspace(&mut self, new_workspace_name: WorkspaceNameBuf) {
        self.inner.rename_workspace(new_workspace_name);
    }

    async fn reset(&mut self, commit: &Commit) -> Result<(), ResetError> {
        self.inner.reset(commit).await
    }

    async fn recover(&mut self, commit: &Commit) -> Result<(), ResetError> {
        self.inner.recover(commit).await
    }

    fn sparse_patterns(&self) -> Result<&[RepoPathBuf], WorkingCopyStateError> {
        self.inner.sparse_patterns()
    }

    async fn set_sparse_patterns(&mut self, patterns: Vec<RepoPathBuf>) -> Result<CheckoutStats, CheckoutError> {
        self.inner.set_sparse_patterns(patterns).await
    }

    async fn finish(self: Box<Self>, operation_id: OperationId) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        kill_point("wc.finish.before");
        let finished = self.inner.finish(operation_id).await?;
        let local = (finished as Box<dyn std::any::Any>)
            .downcast::<LocalWorkingCopy>()
            .map_err(|_| state_error("the inner working copy is not jj's local working copy".into()))?;
        Ok(Box::new(LoomWorkingCopy { inner: *local }))
    }
}

pub(crate) struct LoomWorkingCopyFactory;

impl WorkingCopyFactory for LoomWorkingCopyFactory {
    fn init_working_copy(
        &self,
        store: Arc<JjStore>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        operation_id: OperationId,
        workspace_name: WorkspaceNameBuf,
        settings: &UserSettings,
    ) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        check_layout(&working_copy_path, &state_path)?;
        let inner =
            LocalWorkingCopy::init(store, working_copy_path, state_path, operation_id, workspace_name, settings)?;
        Ok(Box::new(LoomWorkingCopy { inner }))
    }

    fn load_working_copy(
        &self,
        store: Arc<JjStore>,
        working_copy_path: PathBuf,
        state_path: PathBuf,
        settings: &UserSettings,
    ) -> Result<Box<dyn WorkingCopy>, WorkingCopyStateError> {
        check_layout(&working_copy_path, &state_path)?;
        let inner = LocalWorkingCopy::load(store, working_copy_path, state_path, settings)?;
        Ok(Box::new(LoomWorkingCopy { inner }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_copy_state_inside_the_working_copy_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let wc = dir.path().join("wc");
        std::fs::create_dir_all(wc.join(".state")).unwrap();
        assert!(check_layout(&wc, &wc.join(".state")).is_err());
        assert!(check_layout(&wc, &wc).is_err());
        let outside = dir.path().join("store/wc/w");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(check_layout(&wc, &outside).is_ok());
    }
}
