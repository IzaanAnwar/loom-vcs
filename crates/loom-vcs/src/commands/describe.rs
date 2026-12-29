//! `describe`, `commit` and `new`: the change loop.

use super::Command;

pub const COMMANDS: &[Command] = &[
    Command::not_built(&["describe"], "Set a change's description"),
    Command::not_built(&["commit"], "Describe the change and start the next one"),
    Command::not_built(&["new"], "Start a new change"),
];
