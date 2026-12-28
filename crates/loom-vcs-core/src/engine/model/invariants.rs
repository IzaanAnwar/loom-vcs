//! What no publish may break, checked on a transaction before anything of it is written:
//!
//! - **One version:** each change of ours has exactly one visible commit, and no version of it that a later one replaced is
//!   visible again.
//! - **Theirs untouched:** no commit outside ours is rewritten.
//!
//! The walk covers every commit the transaction makes visible, whether or not the store held it before: a write that
//! names a hidden commit by its id is caught as surely as one that writes a new commit. A commit is *ours* when this
//! store wrote it, until it sits under trunk, a tag or a remote branch someone else last pushed; then it is immutable,
//! like every commit another store wrote.

use std::collections::HashSet;

use futures::StreamExt as _;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{MutableRepo, ReadonlyRepo, Repo};
use jj_lib::revset::{RevsetContainingFn, RevsetExpression};

use super::block_on;
use crate::engine::bridge::others_heads;
use crate::engine::store_git::GitStore;
use crate::error::{EngineContext as _, Error, Result};

/// The commits no write may rewrite, as one view sees them.
pub(in crate::engine) struct Immutable<'a> {
    store: &'a GitStore,
    /// Whether a commit is under a tag or a remote branch this store did not push last, trunk among them; `None` when
    /// the view names none.
    under_roots: Option<Box<RevsetContainingFn<'a>>>,
}

impl<'a> Immutable<'a> {
    pub(in crate::engine) fn of(repo: &'a dyn Repo, store: &'a GitStore) -> Result<Self> {
        let view = repo.view();
        let tags = view.git_refs().iter().filter(|(name, _)| name.as_str().starts_with("refs/tags/"));
        let mut roots: Vec<CommitId> = tags.flat_map(|(_, target)| target.adds().flatten().cloned()).collect();
        roots.extend(view.local_tags().flat_map(|(_, target)| target.adds().flatten().cloned()));
        roots.extend(others_heads(store, view)?);
        let under_roots = match roots.is_empty() {
            true => None,
            false => {
                let revset = RevsetExpression::commits(roots).ancestors().evaluate(repo).ctx("finding trunk")?;
                Some(revset.containing_fn())
            }
        };
        Ok(Self { store, under_roots })
    }

    pub(in crate::engine) fn contains(&self, id: &CommitId) -> Result<bool> {
        if !self.store.wrote(id)? {
            return Ok(true);
        }
        match &self.under_roots {
            Some(under) => block_on(under(id)).ctx("checking a commit against trunk"),
            None => Ok(false),
        }
    }
}

/// The commits a check looked at: what the write shows and what it hides, and nothing else, however deep the history
/// under them.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::engine) struct Walked {
    pub shown: usize,
    pub hidden: usize,
}

/// Refuses `tx`, built on `base`, when publishing it would break either: `Superseded` for an old version of a
/// change of ours made visible again, `Immutable` for a commit outside ours rewritten or dropped, `Bug` for a change
/// of ours left with two visible commits.
pub(in crate::engine) fn check(base: &ReadonlyRepo, tx: &MutableRepo, store: &GitStore) -> Result<Walked> {
    let before = RevsetExpression::commits(base.view().heads().iter().cloned().collect()).ancestors();
    let after = RevsetExpression::commits(tx.view().heads().iter().cloned().collect()).ancestors();
    let shown = after.minus(&before).evaluate(tx).ctx("finding what the write shows")?;
    let mut shown_ids = vec![];
    let mut stream = shown.commit_change_ids();
    while let Some(next) = block_on(stream.next()) {
        shown_ids.push(next.ctx("walking what the write shows")?);
    }
    // Every shown commit is looked at before any change is counted: an earlier version shown again also leaves its
    // change with two visible commits, and the refusal must name the cause.
    for (id, change) in &shown_ids {
        if block_on(base.index().has_id(id)).ctx("looking up a commit")? && store.wrote(id)? {
            return Err(Error::Superseded(format!(
                "commit {} is an earlier version of change {}; restore its content into the change instead",
                id.hex(),
                change.reverse_hex()
            )));
        }
    }
    let changes: HashSet<&ChangeId> = shown_ids.iter().map(|(_, change)| change).collect();
    for change in changes {
        let visible = visible_commits(tx, change)?;
        if visible.len() > 1 && visible.iter().map(|id| store.wrote(id)).collect::<Result<Vec<_>>>()?.contains(&true) {
            return Err(Error::Bug(format!(
                "change {} would have {} visible commits",
                change.reverse_hex(),
                visible.len()
            )));
        }
    }
    let immutable = Immutable::of(base, store)?;
    let hides = before.minus(&after).evaluate(tx).ctx("finding what the write hides")?;
    let mut stream = hides.stream();
    let mut hidden = 0;
    while let Some(id) = block_on(stream.next()) {
        let id = id.ctx("walking what the write hides")?;
        hidden += 1;
        if immutable.contains(&id)? {
            return Err(Error::Immutable(format!(
                "commit {} is not ours to rewrite: it is on trunk, a tag or someone else's branch, or another store \
                 wrote it",
                id.hex()
            )));
        }
    }
    Ok(Walked { shown: shown_ids.len(), hidden })
}

/// The commits of `change` that `repo`'s view shows.
pub(in crate::engine) fn visible_commits(repo: &dyn Repo, change: &ChangeId) -> Result<Vec<CommitId>> {
    let targets = block_on(repo.resolve_change_id(change)).ctx("looking up a change")?;
    Ok(targets.iter().flat_map(|t| t.visible_with_offsets().map(|(_, id)| id.clone())).collect())
}

/// The one commit `repo`'s view shows of a change lane code follows, `None` once it is abandoned. Two is a bug: the
/// publisher never lets a change of ours have them.
pub(in crate::engine) fn only_commit(repo: &dyn Repo, change: &ChangeId) -> Result<Option<CommitId>> {
    match visible_commits(repo, change)?.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(id.clone())),
        more => Err(Error::Bug(format!("change {} has {} visible commits", change.reverse_hex(), more.len()))),
    }
}
