//! `sync`.

use super::Command;

pub const COMMANDS: &[Command] =
    &[Command::not_built(&["sync"], "Fetch, land what merged, and restack each stack onto its base")];
