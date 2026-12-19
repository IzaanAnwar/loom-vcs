//! A publish from start to end: refusals first, then each change bottom up, its records written as soon as the remote
//! and the host hold what they name, so a publish cut short resumes where it stopped.

use super::checks;
use super::plan::{Known, Step, plan};
use super::{Change, Options, Published, Publisher, Reason, Stack};
use crate::host::{NewPull, PrState, PullEdit, PullRequest};
use crate::records::{BranchRecord, BranchState, PublishRecord, RecordKind, read, write};
use crate::rule::{Failure, Rule};

/// Publishes `stack` under `options`, and returns each of its changes as published.
pub fn publish(stack: &Stack, options: &Options, publisher: &mut Publisher<'_>) -> Result<Vec<Published>, Failure> {
    if stack.changes.is_empty() {
        return Err(Failure::new(Rule::Usage, "there is no change to publish"));
    }
    checks::stack(stack, options)?;
    let known = know(stack, options, publisher)?;
    if options.new_branch && !known.iter().any(|known| known.renew) {
        return Err(Failure::new(
            Rule::Usage,
            "--new-branch gives a fresh branch to a change whose branch or pull request was taken over, and none here \
             was",
        ));
    }
    let taken = branch_names(publisher)?;
    let steps = plan(stack, &known, options.rebase, publisher.contents, &|name| taken.iter().any(|t| t == name))?;
    for (change, step) in stack.changes.iter().zip(&steps).filter(|(_, step)| step.send.is_some()) {
        checks::outgoing(change, &step.branch, stack, options, publisher.protected, publisher.contents)?;
    }
    let mut published = vec![];
    for ((change, known), step) in stack.changes.iter().zip(known).zip(steps) {
        published.push(match step.send {
            Some(reason) => send(change, known, step, reason, options, publisher)?,
            None => unchanged(change, known, step),
        });
    }
    Ok(published)
}

/// Each change's record and live pull request, and whether it gets a fresh branch: a change whose branch or pull
/// request was taken over refuses the publish, unless `--new-branch` was given.
fn know(stack: &Stack, options: &Options, publisher: &Publisher<'_>) -> Result<Vec<Known>, Failure> {
    let mut known = vec![];
    for change in &stack.changes {
        let record: Option<PublishRecord> =
            read(&*publisher.records, &PublishRecord::key_for(&change.id)).map_err(store_failure)?;
        let Some(record) = record else {
            known.push(Known::default());
            continue;
        };
        let branch: Option<BranchRecord> =
            read(&*publisher.records, &BranchRecord::key_for(publisher.remote, &record.branch))
                .map_err(store_failure)?;
        let live = record.pr.map(|pr| publisher.host.pull(pr)).transpose()?;
        let renew = match checks::taken_over(&record, branch.as_ref(), live.as_ref()) {
            Some(failure) if failure.rule == Rule::Lease || !options.new_branch => return Err(failure),
            Some(_) => true,
            None => false,
        };
        known.push(Known { record: Some(record), live, renew });
    }
    Ok(known)
}

/// Every branch name a change of this store was published under on the remote.
fn branch_names(publisher: &Publisher<'_>) -> Result<Vec<String>, Failure> {
    let records = publisher.records.list(RecordKind::Branch).map_err(store_failure)?;
    let branches: Vec<BranchRecord> = records
        .iter()
        .map(|stored| crate::records::Record::from_stored(stored).map_err(store_failure))
        .collect::<Result<_, _>>()?;
    Ok(branches.into_iter().filter(|b| b.remote == publisher.remote).map(|b| b.branch).collect())
}

fn unchanged(change: &Change, known: Known, step: Step) -> Published {
    let record = known.record.expect("a change never published is always sent");
    Published {
        change: change.id.clone(),
        branch: step.branch,
        base: step.base,
        head: record.sent,
        pr: record.pr,
        url: known.live.map(|pull| pull.url),
        sent: None,
        supersedes: None,
    }
}

/// Pushes one change and opens or updates its pull request, writing its records as each step lands.
fn send(
    change: &Change,
    known: Known,
    step: Step,
    reason: Reason,
    options: &Options,
    publisher: &mut Publisher<'_>,
) -> Result<Published, Failure> {
    let pushed = known.record.as_ref().is_some_and(|record| record.sent == change.commit && !known.renew);
    if !pushed {
        publisher.push.push(&step.branch, &change.commit)?;
    }
    let superseded = known.renew.then(|| known.record.as_ref().and_then(|record| record.pr)).flatten();
    let kept_pr = if known.renew { None } else { known.record.as_ref().and_then(|record| record.pr) };
    let mut record = PublishRecord {
        change: change.id.clone(),
        remote: publisher.remote.to_string(),
        branch: step.branch.clone(),
        sent: change.commit.clone(),
        base: step.base.clone(),
        pr: kept_pr,
    };
    write(publisher.records, &record).map_err(store_failure)?;
    let (title, mut body) = title_and_body(&change.description);
    if let Some(old) = superseded {
        let link = format!("Supersedes {old}.");
        body = if body.is_empty() { link } else { format!("{body}\n\n{link}") };
    }
    let live = if known.renew { None } else { known.live };
    let pull = match live {
        Some(pull) => update(pull, &title, &body, &step.base, publisher)?,
        None => open(&step, &title, &body, options.draft, publisher)?,
    };
    if let Some(old) = superseded {
        publisher.host.comment(old, &format!("Superseded by {}.", pull.number))?;
    }
    record.pr = Some(pull.number);
    write(publisher.records, &record).map_err(store_failure)?;
    let branch = BranchRecord {
        remote: publisher.remote.to_string(),
        branch: step.branch.clone(),
        change: change.id.clone(),
        state: BranchState::Published,
        teammate_head: None,
    };
    write(publisher.records, &branch).map_err(store_failure)?;
    Ok(Published {
        change: change.id.clone(),
        branch: step.branch,
        base: step.base,
        head: change.commit.clone(),
        pr: Some(pull.number),
        url: Some(pull.url),
        sent: Some(reason),
        supersedes: superseded,
    })
}

/// The open pull request of the branch, which a publish cut short may have made already, or a new one.
fn open(step: &Step, title: &str, body: &str, draft: bool, publisher: &Publisher<'_>) -> Result<PullRequest, Failure> {
    let existing = publisher.host.pulls_from(&step.branch)?.into_iter().find(|pull| pull.state == PrState::Open);
    match existing {
        Some(pull) => update(pull, title, body, &step.base, publisher),
        None => publisher.host.create(&NewPull {
            title: title.to_string(),
            body: body.to_string(),
            head: step.branch.clone(),
            base: step.base.clone(),
            draft,
        }),
    }
}

/// Brings a pull request's title, body and base to what the change says now, asking the host only for what differs.
fn update(pull: PullRequest, title: &str, body: &str, base: &str, publisher: &Publisher<'_>) -> Result<PullRequest, Failure> {
    let mut pull = pull;
    if pull.base != base {
        pull = publisher.host.retarget(pull.number, base)?;
    }
    let edit = PullEdit {
        title: (pull.title != title).then(|| title.to_string()),
        body: (pull.body != body).then(|| body.to_string()),
        draft: None,
    };
    if edit != PullEdit::default() {
        pull = publisher.host.edit(pull.number, &edit)?;
    }
    Ok(pull)
}

/// A description's first line as the title, and what follows as the body.
fn title_and_body(description: &str) -> (String, String) {
    let description = description.trim();
    match description.split_once('\n') {
        Some((title, body)) => (title.trim().to_string(), body.trim().to_string()),
        None => (description.to_string(), String::new()),
    }
}

fn store_failure(error: crate::Error) -> Failure {
    Failure::new(Rule::Bug, format!("reading or writing publish records: {error}"))
}
