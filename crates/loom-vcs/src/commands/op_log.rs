//! `op log`.

use super::Command;

pub const COMMANDS: &[Command] = &[Command::not_built(&["op", "log"], "Show the operation log")];
