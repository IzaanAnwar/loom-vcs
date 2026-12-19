//! Every reason publish refuses, checked before anything leaves the machine.

use super::naming::letters;
use super::secrets;
use super::{Change, Contents, Options, Protected, Stack};
use crate::host::{PrState, PullRequest};
use crate::lanes::ids::hex;
use crate::records::{BranchRecord, BranchState, PublishRecord};
use crate::rule::{Failure, Next, Rule};

/// What holds for the whole stack: the copy has the files it publishes, and no change in it is conflicted, since a
/// change's branch carries every change below it.
pub(crate) fn stack(stack: &Stack, options: &Options) -> Result<(), Failure> {
    if options.files_behind > 0 {
        return Err(Failure::new(
            Rule::CopyBehind,
            format!(
                "{} files of this copy are behind its change, so what would be published was never on disk here; \
                 update first",
                options.files_behind
            ),
        )
        .with_next(Next::loom_vcs(&["update"])));
    }
    for (at, change) in stack.changes.iter().enumerate() {
        let above = match stack.changes.len() - at - 1 {
            0 => String::new(),
            n => format!(", and the {n} above it carry it"),
        };
        if !change.conflicts.is_empty() {
            return Err(Failure::new(
                Rule::Conflict,
                format!("change {} has conflicts in {}{above}", letters(&change.id), change.conflicts.join(", ")),
            )
            .with_next(Next::loom_vcs(&["resolve", "--list"])));
        }
        if change.description_conflicted {
            return Err(Failure::new(
                Rule::Conflict,
                format!("change {} has two versions of its description{above}", letters(&change.id)),
            )
            .with_next(Next::loom_vcs(&["describe", &letters(&change.id)])));
        }
        if !change.markers_left.is_empty() {
            let mut failure = Failure::new(
                Rule::MarkersLeft,
                format!(
                    "change {} has resolved files that still hold conflict marker lines: {}. Accept them as content, \
                     or edit them out",
                    letters(&change.id),
                    change.markers_left.join(", ")
                ),
            );
            for path in &change.markers_left {
                failure = failure.with_next(Next::loom_vcs(&["resolve", "--confirm", path]));
            }
            return Err(failure);
        }
    }
    Ok(())
}

/// Why a published change's branch or pull request can no longer take a push, if it cannot: a teammate pushed to it
/// or rewrote it, it was deleted, its pull request was closed, or it landed and is waiting for `sync`.
pub(crate) fn taken_over(
    record: &PublishRecord,
    branch: Option<&BranchRecord>,
    live: Option<&PullRequest>,
) -> Option<Failure> {
    let name = &record.branch;
    let renew = || Next::loom_vcs(&["publish", "--new-branch"]);
    match branch.map(|branch| (branch.state, branch.teammate_head.as_ref())) {
        Some((BranchState::Shared | BranchState::Replaced, teammate)) => {
            let mut failure = Failure::new(
                Rule::SharedBranch,
                format!(
                    "a teammate pushed to {name}; their work stays theirs until you take it in, and pushing would \
                     replace it"
                ),
            );
            if let Some(teammate) = teammate {
                let restore = ["restore", "--from", &hex(teammate.as_bytes()), "--base", &hex(record.sent.as_bytes())];
                failure = failure.with_next(Next::loom_vcs(&restore));
            }
            return Some(failure.with_next(renew()));
        }
        Some((BranchState::Orphaned, _)) => {
            return Some(
                Failure::new(Rule::BranchOrphaned, format!("{name} was deleted on the host without landing"))
                    .with_next(renew()),
            );
        }
        Some((BranchState::Closed, _)) => {
            return Some(
                Failure::new(Rule::PrClosed, format!("the pull request of {name} was closed")).with_next(renew()),
            );
        }
        Some((BranchState::Landed, _)) => return Some(landed(name)),
        Some((BranchState::Unpublished | BranchState::Published, _)) | None => {}
    }
    match live.map(|pull| &pull.state) {
        Some(PrState::Closed) => Some(
            Failure::new(Rule::PrClosed, format!("the pull request of {name} was closed without merging"))
                .with_next(renew()),
        ),
        Some(PrState::Merged { .. }) => Some(landed(name)),
        Some(PrState::Open) | None => None,
    }
}

fn landed(branch: &str) -> Failure {
    Failure::new(Rule::Lease, format!("{branch} landed on the host; sync takes the landing in"))
        .with_next(Next::loom_vcs(&["sync"]))
}

/// What holds for a change that is sent: it says what it is, its branch is not protected, and nothing it adds is a
/// secret or lies in a directory the base does not have, unless `--new` names it.
pub(crate) fn outgoing(
    change: &Change,
    branch: &str,
    stack: &Stack,
    options: &Options,
    protected: &Protected,
    contents: &dyn Contents,
) -> Result<(), Failure> {
    let id = letters(&change.id);
    if change.description.trim().is_empty() {
        return Err(Failure::new(
            Rule::NoDescription,
            format!("change {id} has no description to title its pull request"),
        )
        .with_next(Next::loom_vcs(&["describe", &id])));
    }
    if protected.covers(branch) {
        return Err(Failure::new(Rule::Protected, format!("{branch} is protected: publish never pushes to it")));
    }
    let diff = contents.own_diff(&change.commit)?;
    if let Some(found) = diff.iter().find_map(secrets::scan) {
        return Err(Failure::new(
            Rule::Secret,
            format!("change {id} would publish {} in {}; take it out of the change", found.what, found.path),
        ));
    }
    let mut new_dirs: Vec<&str> = vec![];
    for added in diff.iter().filter(|file| file.before.is_none() && file.after.is_some()) {
        let dir = added.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        let allowed = options.new_paths.iter().any(|new| under(&added.path, new));
        if !allowed && !new_dirs.contains(&dir) && !contents.has_dir(&stack.base_commit, dir)? {
            new_dirs.push(dir);
        }
    }
    if !new_dirs.is_empty() {
        let mut args = vec!["publish"];
        args.extend(new_dirs.iter().flat_map(|dir| ["--new", *dir]));
        return Err(Failure::new(
            Rule::NewPath,
            format!(
                "change {id} adds files in directories {} does not have: {}. Name each with --new if it belongs",
                stack.base_branch,
                new_dirs.join(", ")
            ),
        )
        .with_next(Next::loom_vcs(&args)));
    }
    Ok(())
}

/// Whether `path` is `new` or lies under it.
fn under(path: &str, new: &str) -> bool {
    let new = new.trim_end_matches('/');
    path == new || path.strip_prefix(new).is_some_and(|rest| rest.starts_with('/'))
}
