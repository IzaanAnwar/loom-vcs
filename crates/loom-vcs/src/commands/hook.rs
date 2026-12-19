//! `hook`: a harness's calls into loom-vcs.

use super::Command;

pub const COMMANDS: &[Command] = &[
    Command {
        reads_stdin: true,
        ..Command::not_built(&["hook", "session-start"], "Bind a harness session to this copy")
    },
    Command {
        reads_stdin: true,
        ..Command::not_built(&["hook", "pre-tool"], "Keep a tool call out of a retired folder")
    },
    Command { reads_stdin: true, ..Command::not_built(&["hook", "post-tool"], "Save after a tool call") },
    Command { reads_stdin: true, ..Command::not_built(&["hook", "session-end"], "Unbind a harness session") },
    Command { reads_stdin: true, ..Command::not_built(&["hook", "stop"], "Save when a harness session stops") },
    Command::not_built(&["hook", "install"], "Install loom-vcs's hooks into a harness's user config"),
];
