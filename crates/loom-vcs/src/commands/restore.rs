//! `restore`.

use super::Command;

pub const COMMANDS: &[Command] = &[Command::not_built(&["restore"], "Take files from another revision or operation")];
