//! `shell-init`.

use super::Command;

pub const COMMANDS: &[Command] =
    &[Command::not_built(&["shell-init"], "Print the shell function that follows a copy after an update")];
