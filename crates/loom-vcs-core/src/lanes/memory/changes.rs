//! Every change's state at an operation, as a trie in the history's node store: an operation names all of them by one
//! root, and a new operation shares every node it did not change.

use crate::lanes::history::ChangeTree;
use crate::lanes::ids::{ChangeId, TreeId};
use crate::lanes::trie::{self, NodeStore, Root};
use crate::{Error, Result};

const ONE: u8 = 1;
const DIVERGENT: u8 = 2;
const GONE: u8 = 3;
const IMMUTABLE: u8 = 4;

/// The change's state in `changes`. A change never set has no visible commit.
pub(super) fn get(nodes: &dyn NodeStore, changes: Root, change: &ChangeId) -> Result<ChangeTree> {
    let Some(value) = trie::get(nodes, changes, change.as_bytes())? else { return Ok(ChangeTree::Gone) };
    match value.split_first() {
        Some((&ONE, tree)) => Ok(ChangeTree::One(TreeId::new(tree)?)),
        Some((&DIVERGENT, [])) => Ok(ChangeTree::Divergent),
        Some((&GONE, [])) => Ok(ChangeTree::Gone),
        Some((&IMMUTABLE, tree)) => Ok(ChangeTree::Immutable(TreeId::new(tree)?)),
        _ => Err(Error::Refused(format!("the state of {change:?} is corrupt"))),
    }
}

/// `changes` with the change's state set.
pub(super) fn set(nodes: &mut dyn NodeStore, changes: Root, change: &ChangeId, state: &ChangeTree) -> Result<Root> {
    let value = match state {
        ChangeTree::One(tree) => [&[ONE], tree.as_bytes()].concat(),
        ChangeTree::Divergent => vec![DIVERGENT],
        ChangeTree::Gone => vec![GONE],
        ChangeTree::Immutable(tree) => [&[IMMUTABLE], tree.as_bytes()].concat(),
    };
    Ok(Some(trie::insert(nodes, changes, change.as_bytes(), &value)?))
}
