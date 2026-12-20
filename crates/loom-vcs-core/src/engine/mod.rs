//! The history engine: jj-lib embedded behind loom-vcs's own types. Only this module imports jj-lib.
//!
//! - `store_git`: the store, on jj's git backend. `store`: its types that callers see.
//! - `bridge`: moving commits between a store and git repositories, and between stores as bundles.
//! - `model`: changes, working copies, snapshots, rebase, conflicts and the operation log.
//! - `history`: the lanes engine's history over a store.
//!
//! A store lives in one directory that no agent can write:
//!
//! ```text
//! <store>/store.toml  the store's format
//! <store>/repo/       jj's stores: backend metadata (store/), operations, operation heads, index
//! <store>/bridge/     a bare git repository holding every commit, tree and blob
//! <store>/wc/<wc>/    each working copy's state; the working copy's own tree holds nothing but files
//! <store>/wc-aside/   state of working copies whose making was cut short
//! <store>/locks/      who may publish an operation, and who may make, save or update a working copy, now
//! ```

pub(crate) mod bridge;
mod history;
mod model;
pub mod op_context;
pub mod store;
pub(crate) mod store_git;

pub use self::bridge::{ALWAYS_PROTECTED, FetchReport, PushReport};
pub use self::history::JjHistory;
pub use self::model::{
    Alone, ArchiveFile, ChangeInfo, ChangeNote, Identity, Landed, Landing, ModelReport, Note, OpInfo, Provenance, Repo,
    Rev, SignCallback, SignFn, SnapshotOutcome, StoreOptions, StoreStats, UndoTarget, WaitFn,
};
pub use self::op_context::OperationContext;
pub use self::store::{BackendKind, FsckDepth, FsckReport};
pub use self::store_git::locks::Holder;
pub use self::store_git::sweep::SweepReport;
pub use self::store_git::{FoldReport, KeepPolicy, RecoveryReport};
