//! Keeping commits safe from git's garbage collection without a ref per commit.
//!
//! jj's git backend makes a ref `refs/jj/keep/<id>` for every commit it writes. A store that saves a snapshot per
//! tool call reaches a million of them, and git reads every ref on each fetch (its connectivity check runs against
//! all refs), so fetch slows to seconds. The store therefore folds keep refs, once there are more than a bound, into
//! a chain of archive commits under `refs/loom/kept`: each archive commit's parents are the previous archive commit
//! and up to `PARENTS_PER_COMMIT` kept commits, with the empty tree. Every kept commit stays reachable from a ref, so
//! nothing becomes collectable, and the number of refs stays bounded.
//!
//! Order, so a crash or power cut at any point loses nothing: the archive commits are written and flushed; the
//! chain's ref moves (compare and swap) and is flushed; only then are the folded keep refs deleted. A crash between
//! the last two steps leaves commits both in the chain and under keep refs, which the next fold only deletes.

use std::collections::HashSet;
use std::path::Path;

use gix::objs::Write as _;

use super::op_heads::Flush as _;
use super::{GitStore, collect_locks, durable, set_aside};
use crate::error::{EngineContext as _, Error, Result};
use crate::fault::kill_point;
use crate::git_cmd;

pub(crate) const KEEP_PREFIX: &str = "refs/jj/keep/";
pub(crate) const KEPT_REF: &str = "refs/loom/kept";
pub(crate) const PARENTS_PER_COMMIT: usize = 1000;
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const ZERO: &str = "0000000000000000000000000000000000000000";

/// When the store folds keep refs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeepPolicy {
    /// Fold once there are more keep refs than this.
    pub max_keep_refs: usize,
    /// Count keep refs once every this many published operations (counting reads a directory).
    pub check_every: u64,
}

impl Default for KeepPolicy {
    fn default() -> Self {
        Self { max_keep_refs: 10_000, check_every: 512 }
    }
}

/// What a fold did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FoldReport {
    pub folded: usize,
    pub archive_commits: usize,
}

fn git(git_dir: &Path, args: &[&str], stdin: &str) -> Result<String> {
    let out = git_cmd::run_with_input(git_dir, args, stdin.as_bytes())?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Keep refs, as (commit id, ref name), loose and packed.
pub(crate) fn keep_refs(git_dir: &Path) -> Result<Vec<(String, String)>> {
    let out = git(git_dir, &["for-each-ref", "--format=%(objectname) %(refname)", KEEP_PREFIX], "")?;
    Ok(out.lines().filter_map(|l| l.split_once(' ')).map(|(id, name)| (id.to_string(), name.to_string())).collect())
}

/// Loose keep refs, counted from their directory: cheap enough to run on the snapshot path.
pub(crate) fn loose_keep_ref_count(git_dir: &Path) -> usize {
    std::fs::read_dir(git_dir.join(KEEP_PREFIX)).map(|d| d.filter(|e| e.is_ok()).count()).unwrap_or(0)
}

/// The head of the archive chain, if there is one.
pub(crate) fn kept_head(git_dir: &Path) -> Result<Option<String>> {
    let out = git_cmd::command(git_dir)?
        .args(["rev-parse", "--verify", "--quiet", &format!("{KEPT_REF}^{{commit}}")])
        .output()
        .map_err(Error::io("running git"))?;
    Ok(out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()))
}

/// Folds every keep ref into the archive chain. `when` is the committer time of the archive commits (seconds since
/// the epoch and offset in minutes), from the store's clock.
pub(super) fn fold(store: &GitStore, when: (i64, i32)) -> Result<FoldReport> {
    let git_dir = store.git_dir.as_path();
    let lock_path = git_dir.join("loom-fold.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(Error::io(lock_path.display()))?;
    lock.lock().map_err(Error::io(lock_path.display()))?;

    // Only a fold locks keep refs, and this is the only one running: a lock there was left by one that died.
    let mut locks = vec![];
    collect_locks(&git_dir.join(KEEP_PREFIX), &mut locks);
    locks.iter().try_for_each(|lock| set_aside(&store.root, lock, "locks"))?;

    let refs = keep_refs(git_dir)?;
    if refs.is_empty() {
        return Ok(FoldReport::default());
    }
    let mut ids: Vec<&str> = refs.iter().map(|(id, _)| id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let folded = ids.len();
    let old_head = kept_head(git_dir)?;
    if let Some(head) = &old_head {
        // A fold that died, or could not delete its refs, left them in the chain already.
        let asked: String = ids.iter().map(|id| format!("{id}\n")).chain([format!("^{head}\n")]).collect();
        let listed = git(git_dir, &["rev-list", "--stdin"], &asked)?;
        let outside: HashSet<&str> = listed.lines().collect();
        ids.retain(|id| outside.contains(id));
    }
    let archive_commits = archive(store, &ids, old_head, when)?;
    kill_point("fold.chain.after");

    let deletes: String = refs.iter().map(|(id, name)| format!("delete {name} {id}\n")).collect();
    git(git_dir, &["update-ref", "--stdin"], &deletes)?;
    durable::sync_dir(&git_dir.join(KEEP_PREFIX))?;
    durable::sync_dir(git_dir)?;
    durable::barrier(git_dir)?;
    kill_point("fold.done");
    Ok(FoldReport { folded, archive_commits })
}

/// Adds `ids` to the archive chain, which ends at `head` now. Returns how many archive commits that took.
fn archive(store: &GitStore, ids: &[&str], old_head: Option<String>, when: (i64, i32)) -> Result<usize> {
    if ids.is_empty() {
        return Ok(0);
    }
    let repo = store.git_backend().git_repo();
    let empty = repo.write_buf(gix::objs::Kind::Tree, b"").ctx("writing the empty tree")?;
    debug_assert_eq!(empty.to_hex().to_string(), EMPTY_TREE);
    store.durability.object(EMPTY_TREE);
    let (secs, offset_minutes) = when;
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let tz = format!("{sign}{:02}{:02}", offset_minutes.abs() / 60, offset_minutes.abs() % 60);
    let person = format!("loom-vcs <loom-vcs@localhost> {secs} {tz}");
    let mut head = old_head.clone();
    let mut written = 0;
    for chunk in ids.chunks(PARENTS_PER_COMMIT) {
        let mut raw = format!("tree {EMPTY_TREE}\n");
        for parent in head.iter().map(String::as_str).chain(chunk.iter().copied()) {
            raw.push_str(&format!("parent {parent}\n"));
        }
        raw.push_str(&format!(
            "author {person}\ncommitter {person}\n\nloom vcs: {} commits kept from garbage collection\n",
            chunk.len()
        ));
        let id = repo.write_buf(gix::objs::Kind::Commit, raw.as_bytes()).ctx("writing an archive commit")?;
        let hex = id.to_hex().to_string();
        store.durability.object(&hex);
        head = Some(hex);
        written += 1;
    }
    store.durability.flush()?;
    kill_point("fold.objects.after");

    let new_head = head.expect("at least one archive commit");
    git(&store.git_dir, &["update-ref", KEPT_REF, &new_head, old_head.as_deref().unwrap_or(ZERO)], "")?;
    // The first fold creates `refs/loom`, whose own entry in `refs` must be durable too.
    for dir in ["refs/loom", "refs"] {
        durable::sync_dir(&store.git_dir.join(dir))?;
    }
    durable::barrier(&store.git_dir)?;
    Ok(written)
}
