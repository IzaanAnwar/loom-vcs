//! The library behind loom-vcs: a store, changes, the operation log, working copies, and fetch from and push to git.
//!
//! Only the `engine` module talks to jj-lib; everything else uses this crate's own types.

pub mod engine;
mod error;
pub mod fault;
pub mod git_cmd;
pub mod hook;
pub mod host;
pub mod lanes;
pub mod locate;
pub mod network;
pub mod publish;
pub mod records;
pub mod registry;
pub mod rule;
pub mod seed;
pub mod sync;
pub mod wc;

pub use error::{Error, Result};
