//! Removing record nodes nothing names any more.
//!
//! A write's records share every node they did not change with the last, so what it drops is only the path it
//! rewrote; those nodes stay on disk until a sweep. A sweep is due once more nodes were written since the last one than
//! that one left on disk, which `HEAD` tells in O(1). So the nodes on disk stay within about twice what the last sweep
//! left, and a sweep's work, which is proportional to the nodes on disk, is paid for by the writes that made it due.
//!
//! The sweep marks from `HEAD`'s root without the store lock: nodes never change and nothing else removes one, so a
//! marked node's whole subtree is marked. It then removes what is unmarked in steps of at most `STEP` nodes, each
//! under the store lock, and each first extends the mark from the current `HEAD` through the nodes it has not seen:
//! a node a later write named again, or found under its name, is never removed. One sweep runs at a time
//! (`sweep.lock`, taken without waiting); a hook never runs one, since its reply must not wait on it.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::GitStore;
use super::head::StoreHead;
use super::locks::StoreLock;
use super::nodes::DiskNodes;
use crate::error::{Error, Result};
use crate::fault::kill_point;
use crate::lanes::records;
use crate::lanes::trie::NodeId;

const SWEEP_LOCK: &str = "sweep.lock";
/// The most nodes one step removes under the store lock, which bounds how long a step holds it.
pub(crate) const STEP: usize = 256;

/// What a sweep did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Whether it ran; another one running, or none being due, skips it.
    pub ran: bool,
    pub removed: u64,
    /// Nodes on disk when it ended.
    pub left: u64,
    pub steps: u64,
    /// The longest any step, the last one among them, held the store lock: what a writer waited at most.
    pub longest_hold: Duration,
}

impl GitStore {
    /// Runs a sweep when one is due and no other is running. `lock` takes the store lock for each step.
    pub(crate) fn sweep_if_due(&self, lock: &dyn Fn() -> Result<StoreLock>) -> Result<SweepReport> {
        if !self.head()?.sweep_due() {
            return Ok(SweepReport::default());
        }
        self.sweep(lock)
    }

    /// Runs a sweep now, unless another one is running.
    pub(crate) fn sweep(&self, lock: &dyn Fn() -> Result<StoreLock>) -> Result<SweepReport> {
        let path = self.root.join(SWEEP_LOCK);
        let sweeping = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(Error::io(path.display()))?;
        match sweeping.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(SweepReport::default()),
            Err(std::fs::TryLockError::Error(e)) => return Err(Error::io(path.display())(e)),
        }
        let nodes = DiskNodes::new(&self.root);
        let mut marked = HashSet::new();
        let start = self.head()?;
        mark(&nodes, &start, &mut marked)?;
        let listed = nodes.named()?;
        let unmarked: Vec<NodeId> = listed.iter().filter(|id| !marked.contains(*id)).cloned().collect();
        let mut report = SweepReport { ran: true, ..SweepReport::default() };
        for step in unmarked.chunks(STEP) {
            let _held = lock()?;
            let held_since = Instant::now();
            mark(&nodes, &self.head()?, &mut marked)?;
            for id in step.iter().filter(|id| !marked.contains(id)) {
                nodes.remove(id)?;
                report.removed += 1;
            }
            report.steps += 1;
            report.longest_hold = report.longest_hold.max(held_since.elapsed());
            kill_point("sweep.step");
        }
        let held = lock()?;
        let held_since = Instant::now();
        let head = self.head()?;
        // No write places nodes while the store lock is held, so what is left in `incoming` was left by one that died.
        nodes.clear_incoming()?;
        // What is on disk now was listed and not removed, or placed since, which HEAD counts: no listing under the
        // lock. A write between the first read of HEAD and the listing is counted twice, which only delays the next
        // sweep by that much.
        let placed_since = head.written_since_sweep.saturating_sub(start.written_since_sweep);
        report.left = listed.len() as u64 - report.removed + placed_since;
        let counted = StoreHead { swept_nodes: report.left, written_since_sweep: 0, ..head };
        // The records are the same, so the version stays and no writer has to build again.
        counted.install(&self.root)?;
        report.longest_hold = report.longest_hold.max(held_since.elapsed());
        drop(held);
        Ok(report)
    }
}

/// Adds to `marked` every node the records at `head` reach that it does not hold yet.
fn mark(nodes: &DiskNodes, head: &StoreHead, marked: &mut HashSet<NodeId>) -> Result<()> {
    records::walk(nodes, head.records, marked, &|_| false, &mut |_| Ok(()))
}
