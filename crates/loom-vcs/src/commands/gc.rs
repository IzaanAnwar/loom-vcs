//! `gc`: owner-only, never automatic.

use super::{Command, OwnerOnly};

pub const COMMANDS: &[Command] = &[Command {
    owner_only: OwnerOnly::Always,
    ..Command::not_built(&["gc"], "Free what nothing in the store names any more")
}];
