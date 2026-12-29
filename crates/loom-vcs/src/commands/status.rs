//! `status`.

use super::Command;

pub const COMMANDS: &[Command] = &[Command {
    from_retired: true,
    ..Command::not_built(&["status"], "Show the copy's change, conflicts, stack and what it is behind")
}];
