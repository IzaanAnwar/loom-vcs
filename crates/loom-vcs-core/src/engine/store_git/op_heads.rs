//! The operation-heads store: jj's simple store, made durable, with kill points between its steps for crash tests.
//!
//! Publishing an operation:
//! 1. flushes everything the transaction wrote (objects, operation and view files, metadata, provenance) and issues
//!    one barrier, so nothing the operation refers to can be lost after it becomes visible;
//! 2. adds the new head marker and makes its directory entry durable;
//! 3. removes the old head markers. A crash before this step leaves two heads, which the next load merges into one
//!    operation. Nothing is lost either way, and the markers are empty: the operations themselves are kept.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_heads_store::{OpHeadsStore, OpHeadsStoreError, OpHeadsStoreLock};
use jj_lib::op_store::OperationId;
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;

use super::durable;
use crate::fault::kill_point;

/// Makes everything a transaction wrote durable.
pub(crate) trait Flush: Send + Sync + std::fmt::Debug {
    fn flush(&self) -> crate::Result<()>;
}

#[derive(Debug)]
pub(crate) struct VcsOpHeadsStore {
    inner: SimpleOpHeadsStore,
    heads_dir: PathBuf,
    flush: Option<Arc<dyn Flush>>,
}

fn write_error(new_id: &OperationId, err: crate::Error) -> OpHeadsStoreError {
    OpHeadsStoreError::Write { new_op_id: new_id.clone(), source: err.into() }
}

impl VcsOpHeadsStore {
    pub(crate) const NAME: &'static str = "loom-vcs";

    pub(crate) fn init(dir: &Path, root_op_id: &OperationId) -> Result<Self, OpHeadsStoreError> {
        let inner = SimpleOpHeadsStore::init(dir, root_op_id)
            .map_err(|e| OpHeadsStoreError::Write { new_op_id: root_op_id.clone(), source: e.into() })?;
        Ok(Self { inner, heads_dir: dir.join("heads"), flush: None })
    }

    pub(crate) fn load(dir: &Path, flush: Option<Arc<dyn Flush>>) -> Self {
        Self { inner: SimpleOpHeadsStore::load(dir), heads_dir: dir.join("heads"), flush }
    }
}

#[async_trait]
impl OpHeadsStore for VcsOpHeadsStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn update_op_heads(&self, old_ids: &[OperationId], new_id: &OperationId) -> Result<(), OpHeadsStoreError> {
        kill_point("op_heads.flush.before");
        if let Some(flush) = &self.flush {
            flush.flush().map_err(|e| write_error(new_id, e))?;
        }
        kill_point("op_heads.add.before");
        self.inner.update_op_heads(&[], new_id).await?;
        durable::sync_file(&self.heads_dir.join(new_id.hex())).map_err(|e| write_error(new_id, e))?;
        durable::sync_dir(&self.heads_dir).map_err(|e| write_error(new_id, e))?;
        durable::barrier(&self.heads_dir).map_err(|e| write_error(new_id, e))?;
        kill_point("op_heads.remove_old.before");
        self.inner.update_op_heads(old_ids, new_id).await?;
        // A lost removal leaves an extra head, which the next load merges: no barrier needed.
        durable::sync_dir(&self.heads_dir).map_err(|e| write_error(new_id, e))?;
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
