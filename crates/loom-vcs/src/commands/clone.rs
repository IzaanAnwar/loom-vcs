//! `clone`.

use super::Command;

pub const COMMANDS: &[Command] = &[Command::not_built(&["clone"], "Make a store and a first copy from a git remote")];
