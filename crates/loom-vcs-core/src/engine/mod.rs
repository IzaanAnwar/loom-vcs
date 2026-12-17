//! The history engine: jj-lib embedded behind loom vcs's own types. Only this module imports jj-lib.
//!
//! - `store`: the store contract every commit store implements.
//! - `store_git`: the store on jj's git backend.
//! - `store_native`: the frozen native store, built only with the `native-store` feature.
//! - `bridge`: moving commits between a store and git repositories, and between stores as bundles.
//! - `model`: changes, working copies, snapshots, rebase, conflicts and the operation log, over any store.
//!
//! A store lives in one directory that no agent can write:
//!
//! ```text
//! <store>/store.toml  format version and the oldest format a reader must understand
//! <store>/repo/       jj's stores: backend metadata (store/), operations, operation heads, index
//! <store>/bridge/     a bare git repository: the commit store itself (git backend) or the export target (native)
//! <store>/wc/<wc>/    each working copy's state; the working copy's own tree holds nothing but files
//! <store>/wc-aside/   state of working copies whose making was cut short
//! <store>/locks/      who may publish an operation, and who may make, save or update a working copy, now
//! ```

pub(crate) mod bridge;
mod model;
pub mod op_context;
pub mod store;
mod store_git;
#[cfg(feature = "native-store")]
mod store_native;

pub use self::model::{
    ArchiveFile, ChangeInfo, Identity, OpInfo, Provenance, Repo, Rev, SnapshotOutcome, StoreOptions, StoreStats,
    VerbatimObjects,
};
pub use self::op_context::OperationContext;
pub use self::store::{BackendKind, FsckDepth, FsckReport};
pub use self::store_git::{FoldReport, KeepPolicy, RecoveryReport};
