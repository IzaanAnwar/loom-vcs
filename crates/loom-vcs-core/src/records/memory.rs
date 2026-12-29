//! Records in memory: the reference store for tests of anything that reads or writes records.

use std::collections::BTreeMap;

use super::{RecordKind, RecordStore, Stored};
use crate::Result;

#[derive(Clone, Debug, Default)]
pub struct MemoryRecords {
    records: BTreeMap<(u8, Box<[u8]>), Stored>,
}

impl RecordStore for MemoryRecords {
    fn get(&self, kind: RecordKind, key: &[u8]) -> Result<Option<Stored>> {
        Ok(self.records.get(&(kind.tag(), key.into())).cloned())
    }

    fn list(&self, kind: RecordKind) -> Result<Vec<Stored>> {
        Ok(self
            .records
            .range((kind.tag(), Box::default())..)
            .take_while(|((tag, _), _)| *tag == kind.tag())
            .map(|(_, r)| r.clone())
            .collect())
    }

    fn put(&mut self, record: Stored) -> Result<()> {
        self.records.insert((record.kind.tag(), record.key.clone()), record);
        Ok(())
    }
}
