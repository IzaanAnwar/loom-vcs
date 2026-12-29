//! `save`.

use super::Command;

pub const COMMANDS: &[Command] =
    &[Command { from_retired: true, ..Command::not_built(&["save"], "Save the copy now") }];
