//! Working copies as lanes of generations.
//!
//! A copy is never changed under a writer: an update builds the next generation privately and publishes it with one
//! atomic exchange of names. A lane records which generation is live, which one is being published, and the change the
//! copy follows. Lane code knows backends and histories only through their traits, and never reads a backend's
//! bindings.
//!
//! - `lane`, `ids`, `name_key`: the lane format's types; `codec`: their bytes.
//! - `trie`, `lane_store`: every lane of a store as one persistent value an operation names.
//! - `decide`: the protocol's decisions as pure functions, shared by the engine and the model checker.

mod codec;
pub mod decide;
pub mod ids;
pub mod lane;
pub mod lane_store;
pub mod name_key;
pub mod trie;
