//! The change's fields: which change, its conflicts, backups, and paths a stale write reverted.

use serde::Serialize;

use crate::commands::Context;

#[derive(Debug, Default, Serialize)]
pub struct ChangeFacts {
    pub change: Option<String>,
    /// Conflicted paths.
    pub conflicts: Option<Vec<String>>,
    /// Ids of backups waiting to be applied.
    pub backups: Option<Vec<String>>,
    /// Paths the first save after an update found closer to their old version.
    pub reverted_by_stale_write: Option<Vec<String>>,
}

pub fn collect(_: &Context) -> ChangeFacts {
    ChangeFacts::default()
}
