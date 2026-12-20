//! `undo`.

use super::{Command, OwnerOnly};

pub const COMMANDS: &[Command] = &[Command {
    owner_only: OwnerOnly::WithFlag("--any-actor"),
    ..Command::not_built(&["undo"], "Undo this session's last operation")
}];
