//! The operation-heads store: jj's simple store, with kill points between its steps for crash tests.
//!
//! Publishing an operation adds the new head file, then removes the old heads. A crash between the two leaves two
//! heads, which the next load merges into one operation. Nothing is lost either way.

use std::path::Path;

use async_trait::async_trait;
use jj_lib::op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock};
use jj_lib::op_store::OperationId;
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;

use crate::fault::kill_point;

#[derive(Debug)]
pub(crate) struct LoomOpHeadsStore {
    inner: SimpleOpHeadsStore,
}

impl LoomOpHeadsStore {
    pub(crate) const NAME: &'static str = "loom";

    pub(crate) fn init(dir: &Path, root_op_id: &OperationId) -> Result<Self, OpHeadsStoreError> {
        let inner = SimpleOpHeadsStore::init(dir, root_op_id)
            .map_err(|e| OpHeadsStoreError::Write { new_op_id: root_op_id.clone(), source: e.into() })?;
        Ok(Self { inner })
    }

    pub(crate) fn load(dir: &Path) -> Self {
        Self { inner: SimpleOpHeadsStore::load(dir) }
    }
}

#[async_trait]
impl OpHeadsStore for LoomOpHeadsStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn update_op_heads(&self, old_ids: &[OperationId], new_id: &OperationId) -> Result<(), OpHeadsStoreError> {
        kill_point("op_heads.add.before");
        self.inner.update_op_heads(&[], new_id).await?;
        kill_point("op_heads.remove_old.before");
        self.inner.update_op_heads(old_ids, new_id).await?;
        kill_point("op_heads.remove_old.after");
        Ok(())
    }

    async fn get_op_heads(&self) -> Result<Vec<OperationId>, OpHeadsStoreError> {
        self.inner.get_op_heads().await
    }

    async fn lock(&self) -> Result<Box<dyn OpHeadsStoreLock + '_>, OpHeadsStoreError> {
        self.inner.lock().await
    }
}
