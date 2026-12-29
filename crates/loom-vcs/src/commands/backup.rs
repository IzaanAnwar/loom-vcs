//! `backup list|apply`.

use super::Command;

pub const COMMANDS: &[Command] = &[
    Command::not_built(&["backup", "list"], "List work no change could take"),
    Command::not_built(&["backup", "apply"], "Apply a backup to a change"),
];
