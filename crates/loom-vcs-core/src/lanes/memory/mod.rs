//! The reference backend and history, in memory: generations over a base tree that is never enumerated, published by
//! swapping entries between places. Engine tests and scale runs use them; crash cases are the model checker's.

mod backend;
mod changes;
mod handle;
mod history;
mod journal;
mod trees;
mod world;

pub use self::handle::{MemoryBackend, Outside};
pub use self::history::MemoryHistory;
pub use self::trees::{Costs, tree_from};
pub use self::world::{Act, AreaView, During};
