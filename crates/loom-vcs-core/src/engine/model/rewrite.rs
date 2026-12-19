//! Rewriting changes: saves carried into a change, abandon, and the descendants that follow them.

use jj_lib::backend::{CommitId, MillisSinceEpoch};
use jj_lib::commit::Commit;
use jj_lib::commit_builder::DetachedCommitBuilder;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::{MutableRepo, Repo as _};
use jj_lib::settings::SignBehavior;

use super::{Provenance, Repo, Rev, block_on};
use crate::error::{EngineContext as _, Result};

impl Repo {
    /// Abandons a change: its commit is hidden, and what was above it moves onto its parents.
    pub fn abandon(&self, rev: &Rev<'_>, provenance: &Provenance) -> Result<()> {
        let writer = self.write(provenance)?;
        let commit = self.resolve(&writer.head, rev)?;
        let mut tx = writer.head.start_transaction();
        tx.repo_mut().record_abandoned_commit(&commit);
        writer.commit(tx, &format!("abandon change {}", commit.change_id().reverse_hex()))?;
        Ok(())
    }
}

/// Saves `tree` into `commit`'s change: a new commit, never signed and never reusing an id, with what was above it
/// restacked unsigned too. A save never waits on a signing key; signing happens when a change is sealed.
pub(in crate::engine) fn save_tree(mut_repo: &mut MutableRepo, commit: &Commit, tree: MergedTree) -> Result<Commit> {
    let builder =
        block_on(mut_repo.rewrite_commit(commit)).set_tree(tree).set_sign_behavior(SignBehavior::Drop).detach();
    let saved = block_on(write_unique(mut_repo, builder)).ctx("saving into a change")?;
    block_on(restack(mut_repo, vec![commit.id().clone()], |_| SignBehavior::Drop)).ctx("restacking descendants")?;
    Ok(saved)
}

/// Keeps `tree` whole in a commit no view shows, on the root commit: what a save could not put into any change. Git's
/// garbage collection never takes it while the records name it.
pub(in crate::engine) fn write_backup(mut_repo: &mut MutableRepo, tree: MergedTree) -> Result<Commit> {
    let root = mut_repo.store().root_commit_id().clone();
    let builder =
        mut_repo.new_commit(vec![root], tree).set_description("backup").set_sign_behavior(SignBehavior::Drop).detach();
    block_on(builder.write_hidden()).ctx("writing a backup")
}

/// Restacks the descendants of `roots` (commits this transaction rewrote) onto their new parents, each signed as
/// `sign` decides from the commit it replaces.
pub(super) async fn restack(
    mut_repo: &mut MutableRepo,
    roots: Vec<CommitId>,
    sign: impl Fn(&Commit) -> SignBehavior,
) -> jj_lib::backend::BackendResult<()> {
    mut_repo
        .transform_descendants(roots, async |rewriter| {
            if rewriter.parents_changed() {
                let behavior = sign(rewriter.old_commit());
                rewriter.rebase().await?.set_sign_behavior(behavior).write().await?;
            }
            Ok(())
        })
        .await
}

/// Writes a new commit and makes it visible, never reusing an existing commit id. A change rewritten back to an
/// exact earlier state within the same second (agents revert edits fast) hashes to a commit that already exists,
/// which jj refuses to record as new; the committer time moves forward a second at a time until the id is new.
pub(super) async fn write_unique(
    mut_repo: &mut MutableRepo,
    mut builder: DetachedCommitBuilder,
) -> jj_lib::backend::BackendResult<Commit> {
    loop {
        let candidate = builder.write_hidden().await?;
        let exists = mut_repo
            .index()
            .has_id(candidate.id())
            .await
            .map_err(|err| jj_lib::backend::BackendError::Other(err.into()))?;
        if !exists {
            return builder.attach(mut_repo).write().await;
        }
        let mut committer = builder.committer().clone();
        committer.timestamp.timestamp = MillisSinceEpoch(committer.timestamp.timestamp.0 + 1000);
        builder.set_committer(committer);
    }
}

/// The change's tree `current` with the edits that make `captured` differ from `base`, the tree a copy last saved: a
/// capture applied once. Where both moved a path differently, the change keeps a conflict with both sides as data.
pub(in crate::engine) fn apply_capture(
    current: &MergedTree,
    base: MergedTree,
    captured: &MergedTree,
) -> Result<MergedTree> {
    if captured.tree_ids() == base.tree_ids() {
        return Ok(current.clone());
    }
    if current.tree_ids() == base.tree_ids() {
        return Ok(captured.clone());
    }
    let sides = vec![
        (current.clone(), "change".to_string()),
        (base, "saved".to_string()),
        (captured.clone(), "copy".to_string()),
    ];
    block_on(MergedTree::merge(Merge::from_vec(sides))).ctx("carrying a capture into its change")
}
