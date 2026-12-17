//! loom vcs core: the store, changes, the operation log, working copies, git import and export, and publishing.
//!
//! This crate never depends on a host such as loom. Hosts plug in through extension traits (provenance, leases, sync,
//! policy and events). Only the `engine` module talks to jj-lib; everything else uses this crate's own types.

pub mod clone;
pub mod engine;
mod error;
pub mod fault;
pub mod git_cmd;

pub use error::{Error, Result};
