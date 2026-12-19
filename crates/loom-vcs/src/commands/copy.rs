//! `copy new|list|show|close`.

use super::Command;

pub const COMMANDS: &[Command] = &[
    Command::not_built(&["copy", "new"], "Make a copy: a folder where one session edits one change"),
    Command::not_built(&["copy", "list"], "List the copies of this store"),
    Command::not_built(&["copy", "show"], "Show a copy, its bindings and their liveness"),
    Command::not_built(&["copy", "close"], "Save a copy, archive it and free its name"),
];
