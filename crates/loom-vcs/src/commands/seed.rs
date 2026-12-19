//! `seed refresh`.

use super::Command;

pub const COMMANDS: &[Command] = &[Command::not_built(&["seed", "refresh"], "Rebuild the seed new copies start from")];
