//! `resolve`.

use super::Command;

pub const COMMANDS: &[Command] =
    &[Command::not_built(&["resolve"], "List a conflict's sides, take one, or confirm markers as content")];
