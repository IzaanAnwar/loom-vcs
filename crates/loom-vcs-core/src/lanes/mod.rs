//! Working copies as lanes of generations.
//!
//! A copy is never changed under a writer: an update builds the next generation privately and publishes it with one
//! atomic exchange of names. A lane records which generation is live, which one is being published, and the change the
//! copy follows. Lane code knows backends and histories only through their traits, and never reads a backend's
//! bindings.
//!
//! - `lane`, `ids`, `name_key`: the lane format's types; `codec`: their bytes.
//! - `trie`, `lane_store`: every lane of a store as one persistent value an operation names; `records`: that value
//!   with the rest a store's head names besides its history.
//! - `decide`: the protocol's decisions as pure functions, shared by the engine and the model checker.
//! - `engine`: create, update, archive, save, recover and prune, as runs of the model's steps.
//! - `dirty`, `journal`: what a save must read, mapped from the paths a hook reports, and kept until a save publishes
//!   it.
//! - `history`, `backend`: what lane code needs from the operation log and from where generations live; `memory`:
//!   the reference implementation of both.
//!
//! Status: only the in-memory reference backend exists; there are no generations on disk yet.

pub mod backend;
mod codec;
pub mod decide;
pub mod dirty;
pub mod engine;
pub mod history;
pub mod ids;
pub mod journal;
pub mod lane;
pub mod lane_store;
pub mod memory;
pub mod name_key;
pub mod records;
pub mod trie;
