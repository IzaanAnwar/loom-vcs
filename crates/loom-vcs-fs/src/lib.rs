//! File-system primitives for loom vcs working copies: copy-on-write clone ladders per platform, seed manifests that
//! verify a clone, and the path rules every working copy enforces. This crate knows nothing of the store or the
//! engine, so it builds quickly on every machine a platform spike runs on.

pub mod clone;
mod error;
pub mod manifest;
pub mod paths;

pub use error::{Error, Result};
