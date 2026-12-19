//! Which changes of a stack are sent, to which branches, on which bases.

use super::naming::{first_name, renewed_name};
use super::{Change, Contents, Reason, Stack};
use crate::host::PullRequest;
use crate::lanes::ids::CommitId;
use crate::records::PublishRecord;
use crate::rule::Failure;

/// What is known of a change before deciding.
#[derive(Clone, Debug, Default)]
pub(crate) struct Known {
    pub record: Option<PublishRecord>,
    /// Its pull request as the host shows it now.
    pub live: Option<PullRequest>,
    /// Whether it gets a fresh branch and pull request.
    pub renew: bool,
}

/// One change's place in the publish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub branch: String,
    pub base: String,
    pub send: Option<Reason>,
}

/// Names each change's branch and base, and decides which are sent. `taken` says whether a branch name is in use by
/// any change.
pub(crate) fn plan(
    stack: &Stack,
    known: &[Known],
    rebase: bool,
    contents: &dyn Contents,
    taken: &dyn Fn(&str) -> bool,
) -> Result<Vec<Step>, Failure> {
    let mut names: Vec<String> = vec![];
    for (change, known) in stack.changes.iter().zip(known) {
        let name = match &known.record {
            None => first_name(&change.id, &change.description),
            Some(record) if known.renew => {
                renewed_name(&record.branch, |name| taken(name) || names.iter().any(|chosen| chosen == name))
            }
            Some(record) => record.branch.clone(),
        };
        names.push(name);
    }
    let bases: Vec<String> =
        std::iter::once(stack.base_branch.clone()).chain(names.iter().cloned()).take(names.len()).collect();
    let mut send = vec![];
    for ((change, known), base) in stack.changes.iter().zip(known).zip(&bases) {
        send.push(own_reason(change, known, base, rebase, contents)?);
    }
    settle(&stack.changes, known, &mut send, contents)?;
    Ok(names.into_iter().zip(bases).zip(send).map(|((branch, base), send)| Step { branch, base, send }).collect())
}

/// Why a change is sent for what it holds itself, or `None`.
fn own_reason(
    change: &Change,
    known: &Known,
    base: &str,
    rebase: bool,
    contents: &dyn Contents,
) -> Result<Option<Reason>, Failure> {
    let Some(record) = &known.record else { return Ok(Some(Reason::First)) };
    if known.renew {
        return Ok(Some(Reason::NewBranch));
    }
    if record.pr.is_none() {
        return Ok(Some(Reason::First));
    }
    if rebase {
        return Ok(Some(Reason::Rebase));
    }
    if record.base != base {
        return Ok(Some(Reason::BaseChanged));
    }
    if record.sent == change.commit {
        return Ok(None);
    }
    let edited = !contents.same_patch(&record.sent, &change.commit)?
        || contents.description(&record.sent)?.trim_end() != change.description.trim_end();
    Ok(edited.then_some(Reason::Edited))
}

/// Adds the sends a stack needs to hang together, until none is missing: a change sent sits on a version of the change
/// below that the remote must hold, and a change whose parent's branch gets a new head moves onto it. The bottom
/// change never moves for its base: trunk moving is not a change of ours.
fn settle(
    changes: &[Change],
    known: &[Known],
    send: &mut [Option<Reason>],
    contents: &dyn Contents,
) -> Result<(), Failure> {
    let sent = |at: usize| known[at].record.as_ref().map(|record| &record.sent);
    // Ends when a pass sends nothing more: each pass only ever turns a change from unsent to sent.
    let unsent = |send: &[Option<Reason>]| send.iter().filter(|reason| reason.is_none()).count();
    loop {
        let before = unsent(send);
        for at in (1..changes.len()).rev() {
            if send[at].is_some() && send[at - 1].is_none() && sent(at - 1) != Some(&changes[at - 1].commit) {
                send[at - 1] = Some(Reason::BelowSent);
            }
        }
        for at in 1..changes.len() {
            let (Some(head), None) = (sent(at), send[at]) else { continue };
            let below: &CommitId = match send[at - 1] {
                Some(_) => &changes[at - 1].commit,
                None => known[at - 1]
                    .record
                    .as_ref()
                    .map(|record| &record.sent)
                    .expect("a change never published is always sent"),
            };
            if &contents.parent(head)? != below {
                send[at] = Some(Reason::ParentSent);
            }
        }
        if unsent(send) == before {
            return Ok(());
        }
    }
}
