//! What lane code needs from the history: the head operation and the lanes it names, each change's tree, a few tree
//! operations, and publishing a new operation if the head has not moved. The history's own types stay behind this
//! trait, so lane code never sees jj.

use super::ids::{ChangeId, OpId, TreeId};
use super::lane_store::LaneRoot;
use super::trie::NodeStore;
use crate::Result;

/// An operation and the lanes it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub op: OpId,
    pub lanes: LaneRoot,
}

/// What a change resolves to at an operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeTree {
    /// One visible commit, with this tree.
    One(TreeId),
    /// Several visible commits, from a fetch of rewritten history: loom never picks one.
    Divergent,
    /// No visible commit: the change was abandoned and no rewrite gave the lane a new one.
    Gone,
}

/// A capture applied to a change once: `captured` minus `base`, three-way merged onto the change's current tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Carry {
    pub change: ChangeId,
    pub base: TreeId,
    pub captured: TreeId,
}

/// One operation to publish: the lanes after it, and the captures it applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub lanes: LaneRoot,
    pub carries: Vec<Carry>,
    /// Trees kept whole because no single commit could take them, such as a capture during divergence.
    pub backups: Vec<TreeId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Published {
    Done(Box<Head>),
    /// The head moved since `base`; nothing was published. The caller rebuilds its edit on the new head.
    Moved,
}

/// A file's bytes at a path, as a tree holds them.
pub type FileBytes = Box<[u8]>;

/// Reading and editing trees by path. Paths are `/`-separated and relative to the copy's root.
pub trait Trees {
    fn empty_tree(&mut self) -> Result<TreeId>;
    fn file(&self, tree: &TreeId, path: &str) -> Result<Option<FileBytes>>;
    /// The tree with each path set to its bytes, or removed when `None`. Costs what the edits touch, not the tree.
    fn edit(&mut self, base: &TreeId, edits: &[(String, Option<FileBytes>)]) -> Result<TreeId>;
}

/// The operation log, as lane code sees it.
pub trait History {
    fn head(&self) -> Result<Head>;
    fn change_tree(&self, at: &Head, change: &ChangeId) -> Result<ChangeTree>;
    /// Publishes `edit` on `base` only if `base` is still the head (compare and swap), durably.
    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published>;
    /// Held across a rebuild after lost compares: no other publish moves the head while it is held.
    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>>;
    fn trees(&self) -> &dyn Trees;
    fn trees_mut(&mut self) -> &mut dyn Trees;
    /// Where the lane tries' nodes live.
    fn nodes(&self) -> &dyn NodeStore;
    fn nodes_mut(&mut self) -> &mut dyn NodeStore;
}

/// The publisher lock, released when dropped.
pub trait PublisherLock {}
