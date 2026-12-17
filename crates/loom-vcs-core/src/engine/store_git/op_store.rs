//! jj's operation store, wrapped so that nothing in it is ever removed.

use std::time::SystemTime;

use async_trait::async_trait;
use jj_lib::object_id::{HexPrefix, PrefixResolution};
use jj_lib::op_store::{OpStore, OpStoreError, OpStoreResult, Operation, OperationId, View, ViewId};
use jj_lib::simple_op_store::SimpleOpStore;

#[derive(Debug)]
pub(crate) struct LoomOpStore(pub(crate) SimpleOpStore);

#[async_trait]
impl OpStore for LoomOpStore {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn root_operation_id(&self) -> &OperationId {
        self.0.root_operation_id()
    }

    async fn read_view(&self, id: &ViewId) -> OpStoreResult<View> {
        self.0.read_view(id).await
    }

    async fn write_view(&self, contents: &View) -> OpStoreResult<ViewId> {
        self.0.write_view(contents).await
    }

    async fn read_operation(&self, id: &OperationId) -> OpStoreResult<Operation> {
        self.0.read_operation(id).await
    }

    async fn write_operation(&self, contents: &Operation) -> OpStoreResult<OperationId> {
        self.0.write_operation(contents).await
    }

    async fn resolve_operation_id_prefix(&self, prefix: &HexPrefix) -> OpStoreResult<PrefixResolution<OperationId>> {
        self.0.resolve_operation_id_prefix(prefix).await
    }

    async fn gc(&self, _head_ids: &[OperationId], _keep_newer: SystemTime) -> OpStoreResult<()> {
        // Operations are history; removing them is an explicit owner command.
        Err(OpStoreError::Other("garbage collection is an explicit owner command".into()))
    }
}
