//! Working copies: materializing directories cheaply, seeds and verification. The file-system primitives live in
//! `loom-vcs-fs`, which has no engine dependency, so platform spikes build it alone.

pub use loom_vcs_fs::{clone, manifest, paths};
