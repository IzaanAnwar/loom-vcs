//! The library behind loom-vcs: a store, changes, the operation log, working copies, and fetch from and push to git.
//!
//! Only the `engine` module talks to jj-lib; everything else uses this crate's own types.

pub mod engine;
mod error;
pub mod fault;
pub mod git_cmd;
pub mod lanes;
pub mod network;
pub mod wc;

pub use error::{Error, Result};
