//! `abandon`.

use super::{Command, OwnerOnly};

pub const COMMANDS: &[Command] = &[Command {
    owner_only: OwnerOnly::WithFlag("--force"),
    ..Command::not_built(&["abandon"], "Drop a change, recoverably")
}];
