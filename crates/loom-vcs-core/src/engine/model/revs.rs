//! Resolving what a person or an agent names (a change, a commit, a branch) to the commits it means.

use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::repo::Repo;

use super::block_on;
use crate::error::{EngineContext as _, Error, Result};

/// The commits of `change` that `repo`'s view shows.
pub(in crate::engine) fn visible_commits(repo: &dyn Repo, change: &ChangeId) -> Result<Vec<CommitId>> {
    let targets = block_on(repo.resolve_change_id(change)).ctx("looking up a change")?;
    Ok(targets.iter().flat_map(|t| t.visible_with_offsets().map(|(_, id)| id.clone())).collect())
}

/// The one commit `repo`'s view shows of a change lane code follows, `None` once it is abandoned. Two is a bug: the
/// publisher never lets a change of ours have them (I1).
pub(in crate::engine) fn only_commit(repo: &dyn Repo, change: &ChangeId) -> Result<Option<CommitId>> {
    match visible_commits(repo, change)?.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(id.clone())),
        more => Err(Error::Bug(format!("change {} has {} visible commits", change.reverse_hex(), more.len()))),
    }
}
