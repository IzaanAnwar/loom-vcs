//! `revert`: the only way to back out a landed change, since trunk is immutable.

use super::Command;

pub const COMMANDS: &[Command] = &[Command::not_built(&["revert"], "Back out a landed change with a new change")];
