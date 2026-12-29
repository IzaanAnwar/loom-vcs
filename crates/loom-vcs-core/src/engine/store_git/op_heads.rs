//! jj's operation heads, read from `<store>/HEAD`.
//!
//! jj keeps a set of heads that any process may add to and merges them when it loads; loom-vcs has one commit point
//! and one writer at a time, so the set always has exactly the operation `HEAD` names and every jj path that loads
//! "the head" loads that one. Nothing here writes: an operation becomes current only through the publisher, so a stray
//! `UnpublishedOperation::publish` fails instead of starting a second truth.
//!
//! `op_heads/type` still names this store, and nothing else is in `op_heads/`: jj's own tools pick the store by that
//! file, and refuse one they do not know, so plain `jj` never writes a head beside `HEAD`.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use jj_lib::op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock};
use jj_lib::op_store::OperationId;

use super::head::{HEAD_FILE, StoreHead};

#[derive(Debug)]
pub(crate) struct VcsOpHeadsStore {
    root: PathBuf,
}

impl VcsOpHeadsStore {
    pub(crate) const NAME: &'static str = "loom-vcs";

    /// `root` is the store's directory, where `HEAD` is.
    pub(crate) fn new(root: &Path) -> Self {
        Self { root: root.to_path_buf() }
    }
}

fn not_through_head() -> Box<dyn std::error::Error + Send + Sync> {
    format!("an operation is published only by renaming a new {HEAD_FILE} in").into()
}

#[async_trait]
impl OpHeadsStore for VcsOpHeadsStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn update_op_heads(&self, _old_ids: &[OperationId], new_id: &OperationId) -> Result<(), OpHeadsStoreError> {
        Err(OpHeadsStoreError::Write { new_op_id: new_id.clone(), source: not_through_head() })
    }

    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        let head = StoreHead::read(&self.root).map_err(|e| OpHeadsStoreError::Read(e.into()))?;
        Ok(vec![head.op])
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        Err(OpHeadsStoreError::Lock(not_through_head()))
    }
}
