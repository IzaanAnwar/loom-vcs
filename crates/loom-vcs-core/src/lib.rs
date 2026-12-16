//! loom vcs core: the store, changes, the operation log, working copies, git import and export, and publishing.
//!
//! This crate never depends on loom. Hosts such as loom plug in through the extension traits (provenance, leases,
//! sync, policy and events).
