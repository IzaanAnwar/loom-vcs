//! jj's operation store, wrapped so that each operation and view file it writes is flushed, with its directory entry,
//! before the operation head that points at it exists.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use jj_lib::object_id::{HexPrefix, ObjectId as _, PrefixResolution};
use jj_lib::op_store::{OpStore, OpStoreError, OpStoreResult, Operation, OperationId, View, ViewId};
use jj_lib::simple_op_store::SimpleOpStore;

use super::durable::Pending;

#[derive(Debug)]
pub(crate) struct LoomOpStore {
    inner: SimpleOpStore,
    dir: PathBuf,
    pending: Arc<Pending>,
}

impl LoomOpStore {
    pub(crate) fn new(inner: SimpleOpStore, dir: &Path, pending: Arc<Pending>) -> Self {
        Self { inner, dir: dir.to_path_buf(), pending }
    }
}

#[async_trait]
impl OpStore for LoomOpStore {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn root_operation_id(&self) -> &OperationId {
        self.inner.root_operation_id()
    }

    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        self.inner.read_view(id).await
    }

    async fn write_view(&self, contents: &View) -> OpStoreResult<ViewId> {
        let id = self.inner.write_view(contents).await?;
        self.pending.file(self.dir.join("views").join(id.hex()));
        Ok(id)
    }

    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<Operation> {
        self.inner.read_operation(id).await
    }

    async fn write_operation(&self, contents: &Operation) -> OpStoreResult<OperationId> {
        let id = self.inner.write_operation(contents).await?;
        self.pending.file(self.dir.join("operations").join(id.hex()));
        Ok(id)
    }

    async fn resolve_operation_id_prefix(&self, prefix: &HexPrefix) -> OpStoreResult<PrefixResolution<OperationId>> {
        self.inner.resolve_operation_id_prefix(prefix).await
    }

    async fn gc(&self, _head_ids: &[OperationId], _keep_newer: SystemTime) -> OpStoreResult<()> {
        // Operations are history; removing them is an explicit owner command.
        Err(OpStoreError::Other("garbage collection is an explicit owner command".into()))
    }
}
