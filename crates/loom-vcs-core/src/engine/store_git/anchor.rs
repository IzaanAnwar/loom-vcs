//! Keeping the trees the records name through git's garbage collection.
//!
//! A tree the records name is reachable from no git ref: it is not a commit, and a ref per tree would cost every
//! fetch, as keep refs do (`keep`). So `gc` keeps them for exactly as long as git collects: one anchor commit, whose
//! tree holds every named tree sharded by the first two hex digits of its id, is put under `ANCHOR_REF` and removed
//! after. A crash in between leaves a ref the next `gc` replaces. Commits stay kept by their keep refs.

use std::collections::{BTreeMap, BTreeSet};

use gix::objs::Write as _;
use jj_lib::backend::TreeId;
use jj_lib::object_id::ObjectId as _;

use super::GitStore;
use super::locks::StoreLock;
use super::nodes::DiskNodes;
use crate::engine::history::git_tree_of;
use crate::error::{EngineContext as _, Result};
use crate::git_cmd;
use crate::lanes::records::Records;

pub(crate) const ANCHOR_REF: &str = "refs/loom-vcs/anchor";
/// The anchor is never read as history and its ref lives only while git collects, so it carries no real time.
const PERSON: &str = "loom-vcs <loom-vcs@localhost> 0 +0000";

impl GitStore {
    /// Runs `collect` with every tree the records at the head name reachable from `ANCHOR_REF`. Under the store lock
    /// (`_lock`), so no write names a tree the anchor misses.
    pub(crate) fn anchored<T>(&self, _lock: &StoreLock, collect: impl FnOnce() -> Result<T>) -> Result<T> {
        let anchor = self.write_anchor(&self.named_trees()?)?;
        git_cmd::run(&self.git_dir, ["update-ref", ANCHOR_REF, &anchor])?;
        let collected = collect();
        git_cmd::run(&self.git_dir, ["update-ref", "-d", ANCHOR_REF])?;
        collected
    }

    /// The git trees that keep every tree the records at the head name.
    pub(crate) fn named_trees(&self) -> Result<BTreeSet<TreeId>> {
        let nodes = DiskNodes::new(&self.root);
        let records = Records::read(&nodes, self.head()?.records)?;
        let backups = records.backups(&nodes)?.into_iter().map(|(_, tree)| tree);
        records.lanes.trees(&nodes)?.into_iter().chain(backups).map(|tree| git_tree_of(&tree)).collect()
    }

    /// Writes the anchor commit over `trees` and returns its id.
    fn write_anchor(&self, trees: &BTreeSet<TreeId>) -> Result<String> {
        let repo = self.git_backend().git_repo();
        let write = |kind, raw: &[u8]| -> Result<gix::ObjectId> {
            let id = repo.write_buf(kind, raw).ctx("writing the gc anchor")?;
            self.durability.object(&id.to_hex().to_string());
            Ok(id)
        };
        // In id order, which is the order git keeps a tree's entries in when every name has the same length.
        let mut shards: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        for tree in trees {
            let hex = tree.hex();
            let shard = shards.entry(hex[..2].to_string()).or_default();
            shard.extend(format!("40000 {}\0", &hex[2..]).bytes().chain(tree.as_bytes().iter().copied()));
        }
        let mut top = vec![];
        for (shard, raw) in shards {
            let id = write(gix::objs::Kind::Tree, &raw)?;
            top.extend(format!("40000 {shard}\0").bytes().chain(id.as_bytes().iter().copied()));
        }
        let top = write(gix::objs::Kind::Tree, &top)?;
        let commit = format!(
            "tree {top}\nauthor {PERSON}\ncommitter {PERSON}\n\nloom-vcs: the trees the records name, kept while git \
             collects garbage\n"
        );
        let commit = write(gix::objs::Kind::Commit, commit.as_bytes())?;
        // Placed in the store for git to see; not made durable, since nothing needs the anchor after a power cut.
        self.durability.place_written()?;
        Ok(commit.to_hex().to_string())
    }
}
