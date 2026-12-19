//! Which changes landed, as the history engine asks while it merges and undoes. Landings sit outside undo: an undo
//! over a landed change leaves it landed, and the engine puts each landing an undo touched back in the same publish.

use std::collections::BTreeSet;

use super::{LandingRecord, Record as _, RecordStore, read};
use crate::Result;
use crate::lanes::ids::{ChangeId, CommitId};

pub trait Landed {
    /// The change's landing, if it landed.
    fn landed(&self, change: &ChangeId) -> Result<Option<LandingRecord>>;

    /// Every commit a landing names, sent or landed: trunk's history holds them, so no rewrite may touch them. Read
    /// from the commits each record keeps beside it, without decoding one, so a publish can check every commit it
    /// would rewrite against one set.
    fn landed_commits(&self) -> Result<BTreeSet<CommitId>>;

    /// The landings among `touched` that an undo must put back: each change stays landed at its landed commit, and
    /// its carry, if any, stays the change that holds its later work.
    fn reapply(&self, touched: &[ChangeId]) -> Result<Vec<LandingRecord>> {
        touched.iter().filter_map(|change| self.landed(change).transpose()).collect()
    }
}

impl<S: RecordStore + ?Sized> Landed for S {
    fn landed(&self, change: &ChangeId) -> Result<Option<LandingRecord>> {
        read(self, &LandingRecord::key_for(change))
    }

    fn landed_commits(&self) -> Result<BTreeSet<CommitId>> {
        Ok(self.list(LandingRecord::KIND)?.into_iter().flat_map(|stored| stored.commits).collect())
    }
}
