//! `diff`.

use super::Command;

pub const COMMANDS: &[Command] = &[Command::not_built(&["diff"], "Show a change's own diff")];
