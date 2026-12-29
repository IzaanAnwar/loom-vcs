//! `publish`.

use super::Command;

pub const COMMANDS: &[Command] = &[Command::not_built(&["publish"], "Send changes as branches and pull requests")];
