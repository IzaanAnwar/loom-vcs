//! The envelope's shared fields, which every command reports about the copy it ran in. Each provider owns its own
//! fields; a field a provider does not know yet is `null`.

pub mod changes;
mod copy;
mod stack;

pub use self::copy::locator;

use serde::Serialize;

use crate::commands::Context;

#[derive(Debug, Default, Serialize)]
pub struct Facts {
    #[serde(flatten)]
    pub copy: copy::CopyFacts,
    #[serde(flatten)]
    pub changes: changes::ChangeFacts,
    #[serde(flatten)]
    pub stack: stack::StackFacts,
}

impl Facts {
    pub fn collect(ctx: &Context) -> Self {
        Self { copy: copy::collect(ctx), changes: changes::collect(ctx), stack: stack::collect(ctx) }
    }
}
