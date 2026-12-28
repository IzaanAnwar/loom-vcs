//! What lane code needs from the history: the head operation and the lanes it names, each change's tree, a few tree
//! operations, and publishing a new operation if the head has not moved. The history's own types stay behind this
//! trait, so lane code never sees jj.

use std::time::Instant;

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
    /// One visible commit, with this tree, that no save may rewrite: it is on trunk, a tag or someone else's branch,
    /// or another store wrote it. A capture is kept whole in a backup instead.
    Immutable(TreeId),
    /// Several visible commits, none of them ours: another store rewrote a change a copy follows. loom never picks
    /// one; a capture is kept whole in a backup until a person does.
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

/// What a tree holds at a path: a file's bytes and how it is checked out, or a link's target.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct File {
    pub kind: FileKind,
    pub bytes: FileBytes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileKind {
    Normal,
    Executable,
    /// A symbolic link; the bytes are its target, never followed.
    Symlink,
    /// Another repository's commit pinned at this path; the bytes are its id. A copy never reads inside one.
    Gitlink,
}

impl File {
    pub fn normal(bytes: impl Into<FileBytes>) -> Self {
        Self { kind: FileKind::Normal, bytes: bytes.into() }
    }
}

/// Reading and editing trees by path. Paths are `/`-separated and relative to the copy's root.
pub trait Trees {
    fn empty_tree(&mut self) -> Result<TreeId>;
    fn file(&self, tree: &TreeId, path: &str) -> Result<Option<File>>;
    /// The tree with each path set to its file, or removed when `None`. Costs what the edits touch, not the tree.
    fn edit(&mut self, base: &TreeId, edits: &[(String, Option<File>)]) -> Result<TreeId>;
    /// The edits that make `from` into `to`, in path order. Costs what differs, not the trees: a build from a tree
    /// already on disk writes only that.
    fn diff(&self, from: &TreeId, to: &TreeId) -> Result<Vec<(String, Option<File>)>>;
    /// Every path the tree holds and its kind, in path order, without reading any file's bytes.
    fn paths(&self, tree: &TreeId) -> Result<Vec<(String, FileKind)>>;
    /// The paths `base` holds conflicted and `edited` holds resolved with marker lines still in them: a resolution
    /// nobody may publish until a person confirms the lines are content.
    fn markers_left(&self, base: &TreeId, edited: &TreeId) -> Result<Vec<String>>;
}

/// The operation log, as lane code sees it.
pub trait History {
    fn head(&self) -> Result<Head>;
    fn change_tree(&self, at: &Head, change: &ChangeId) -> Result<ChangeTree>;
    /// Publishes `edit` on `base` only if `base` is still the head (compare and swap), durably.
    fn publish(&mut self, base: &Head, edit: Edit) -> Result<Published>;
    /// Whether a backup of exactly this tree is kept already.
    fn holds_backup(&self, tree: &TreeId) -> Result<bool>;
    /// Held across a rebuild after lost compares: no other publish moves the head while it is held.
    fn lock_publisher(&mut self) -> Result<Box<dyn PublisherLock>>;
    /// Ends this history's waits for the publisher lock at `until`: a publish, or `lock_publisher`, still waiting then
    /// returns `Error::Busy` with nothing written. `None` waits as long as it takes.
    fn bound_waits(&mut self, until: Option<Instant>);
    fn trees(&self) -> &dyn Trees;
    fn trees_mut(&mut self) -> &mut dyn Trees;
    /// Removes what no head names any more, when enough was written since it last ran. Never from a hook, whose reply
    /// must not wait on it. Readers that meet what it removed read the new head and start over.
    fn sweep_if_due(&mut self) -> Result<()>;
    /// Where the lane tries' nodes live.
    fn nodes(&self) -> &dyn NodeStore;
    fn nodes_mut(&mut self) -> &mut dyn NodeStore;
}

/// The publisher lock, released when dropped.
pub trait PublisherLock {}
