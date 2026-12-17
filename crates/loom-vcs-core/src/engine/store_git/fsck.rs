//! The store's consistency check: every operation and view loads, every commit a view names is readable, every such
//! commit is reachable from a git ref (so git's garbage collection could never remove it), git's own connectivity
//! holds, and the provenance log parses.

use std::collections::{BTreeSet, HashSet};

use jj_lib::backend::{Backend as _, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::OpHeadsStore as _;
use jj_lib::op_store::{OperationId, RefTarget, View};

use super::GitStore;
use super::provenance;
use crate::engine::model::block_on;
use crate::engine::store::{FsckDepth, FsckReport};
use crate::error::{EngineContext as _, Result};
use crate::git_cmd;

/// Operations read by a sample check, newest first from each head.
const SAMPLE_OPERATIONS: usize = 100;

fn targets(target: &RefTarget, out: &mut BTreeSet<CommitId>) {
    out.extend(target.iter().flatten().cloned());
}

/// Every commit a view names.
pub(super) fn commits_of(view: &View, out: &mut BTreeSet<CommitId>) {
    out.extend(view.head_ids.iter().cloned());
    out.extend(view.wc_commit_ids.values().cloned());
    for target in view.local_bookmarks.values().chain(view.local_tags.values()).chain(view.git_refs.values()) {
        targets(target, out);
    }
    for target in view.git_heads.values() {
        targets(target, out);
    }
    for remote in view.remote_views.values() {
        for r in remote.bookmarks.values().chain(remote.tags.values()) {
            targets(&r.target, out);
        }
    }
}

pub(crate) fn fsck(store: &GitStore, depth: FsckDepth) -> Result<FsckReport> {
    let mut report = FsckReport::default();
    let op_store = &store.stores.op_store;
    let heads = block_on(store.stores.op_heads.get_op_heads()).ctx("reading operation heads")?;
    if heads.is_empty() {
        report.problems.push("there are no operation heads".into());
    }
    let limit = if depth == FsckDepth::Sample { SAMPLE_OPERATIONS } else { usize::MAX };
    let mut seen: HashSet<OperationId> = HashSet::new();
    let mut queue: Vec<OperationId> = heads;
    let mut commits = BTreeSet::new();
    while let Some(id) = queue.pop() {
        if seen.len() >= limit || !seen.insert(id.clone()) {
            continue;
        }
        if &id == op_store.root_operation_id() {
            continue;
        }
        let op = match block_on(op_store.read_operation(&id)) {
            Ok(op) => op,
            Err(e) => {
                report.problems.push(format!("operation {} does not load: {e}", id.hex()));
                continue;
            }
        };
        report.operations += 1;
        match block_on(op_store.read_view(&op.view_id)) {
            Ok(view) => commits_of(&view, &mut commits),
            Err(e) => report.problems.push(format!("the view of operation {} does not load: {e}", id.hex())),
        }
        // Commits only an operation's predecessor map names (rewritten twice within one transaction) are still
        // needed to rebuild the index and walk a change's evolution.
        for (new, old) in op.commit_predecessors.iter().flatten() {
            commits.insert(new.clone());
            commits.extend(old.iter().cloned());
        }
        queue.extend(op.parents.iter().cloned());
    }
    let root = store.backend.root_commit_id().clone();
    commits.remove(&root);
    for id in &commits {
        report.commits += 1;
        if let Err(e) = block_on(store.backend.read_commit(id)) {
            report.problems.push(format!("commit {} does not read: {e}", id.hex()));
        }
    }
    // Commits a view names must be reachable from a git ref; otherwise a `git gc` could delete them.
    if !commits.is_empty() {
        let mut stdin = String::new();
        for id in &commits {
            stdin.push_str(&id.hex());
            stdin.push('\n');
        }
        let unsafe_ids = rev_list_not_all(store, &stdin)?;
        for id in unsafe_ids {
            report.problems.push(format!("commit {id} is not reachable from any git ref; git gc could remove it"));
        }
    }
    if depth != FsckDepth::Sample {
        let out = git_cmd::command(&store.git_dir)?
            // Full verification reads every object, so a damaged blob whose file still exists is found too.
            .args(["fsck", "--no-dangling", "--no-progress"])
            .output()
            .map_err(crate::Error::io("running git fsck"))?;
        report.problems.extend(damage(&out).map(|d| format!("git fsck: {d}")));
        if let Ok(buf) = std::fs::read(store.provenance.path()) {
            let scanned = provenance::scan(&buf);
            let recovered = store.provenance.recovered_ranges(&store.root.join(super::TORN_DIR));
            for range in scanned.torn {
                // A torn tail is the expected trace of a crash mid-append, and a tail recovery already set aside stays
                // the same bytes after later appends; damage anywhere else is a problem.
                if range.end != buf.len() && !recovered.contains(&range) {
                    report.problems.push(format!("provenance.log bytes {}..{} are damaged", range.start, range.end));
                }
            }
        }
    }
    if depth == FsckDepth::Reindex {
        store.stores.index.reinit().ctx("clearing the commit index")?;
    }
    Ok(report)
}

fn rev_list_not_all(store: &GitStore, stdin: &str) -> Result<Vec<String>> {
    let out = git_cmd::run_with_input(&store.git_dir, ["rev-list", "--stdin", "--not", "--all"], stdin.as_bytes())?;
    Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect())
}

/// Damage `git fsck` found, or `None`. An object that fails one of git's format rules is not damaged: its id proves
/// its bytes are the ones its author wrote, and imported history holds whatever older tools wrote (an odd time zone,
/// an unsorted tree). Those lines are dropped; a missing, unreadable or altered object, a broken link or a bad ref
/// is damage.
fn damage(out: &std::process::Output) -> Option<String> {
    if out.status.success() {
        return None;
    }
    let (stderr, stdout) = (String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    let (format, other): (Vec<&str>, Vec<&str>) =
        stderr.lines().chain(stdout.lines()).filter(|l| !l.starts_with("notice: ")).partition(|l| is_format_rule(l));
    // git exits with a sum of causes. A format rule alone explains a failed object (1) and a failed pack (4), which
    // is a pack holding such an object; every other cause behind them prints its own line.
    let explained = out.status.code().is_some_and(|causes| causes & !(1 | 4) == 0);
    if other.is_empty() && !format.is_empty() && explained {
        return None;
    }
    Some(if other.is_empty() { format!("it failed ({})", out.status) } else { other.join("; ") })
}

/// Whether a line of `git fsck` reports a format rule: `error in <type> <id>: <ruleName>: <explanation>`. Damage
/// has no rule name there (`error in tree <id>: broken links`).
fn is_format_rule(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("error in ").or_else(|| line.strip_prefix("warning in ")) else { return false };
    let mut parts = rest.splitn(3, ": ");
    let (_object, rule, explanation) = (parts.next(), parts.next(), parts.next());
    explanation.is_some() && rule.is_some_and(|r| !r.is_empty() && r.chars().all(|c| c.is_ascii_alphanumeric()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_rules_are_told_from_damage() {
        for rule in [
            "error in commit 1234: badTimezone: invalid author/committer line - bad time zone",
            "error in tree 1234: treeNotSorted: not properly sorted",
            "warning in tree 1234: zeroPaddedFilemode: contains zero-padded file modes",
        ] {
            assert!(is_format_rule(rule), "{rule}");
        }
        for damage in [
            "error in tree 1234: broken links",
            "error: 1234: object corrupt or missing: objects/12/34",
            "missing blob 1234",
            "broken link from    tree 1234",
            "error: refs/heads/x: badRefContent: garbage",
            "error: 1234: hash mismatch, objects/12/34",
        ] {
            assert!(!is_format_rule(damage), "{damage}");
        }
    }
}
