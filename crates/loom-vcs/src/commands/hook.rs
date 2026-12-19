//! `hook`: a harness's calls into loom-vcs. Every hook runs from a retired folder too, since keeping a call out of
//! one is what `pre-tool` is for.

use super::{Command, Hook};

const fn hook(path: &'static [&'static str], about: &'static str, hook: Hook) -> Command {
    Command { from_retired: true, hook: Some(hook), ..Command::not_built(path, about) }
}

pub const COMMANDS: &[Command] = &[
    hook(&["hook", "session-start"], "Bind a harness session to this copy", Hook::Event),
    hook(&["hook", "pre-tool"], "Keep a tool call out of a retired folder", Hook::PreTool),
    hook(&["hook", "post-tool"], "Save after a tool call", Hook::Event),
    hook(&["hook", "session-end"], "Unbind a harness session", Hook::Event),
    hook(&["hook", "stop"], "Save when a harness session stops", Hook::Event),
    Command::not_built(&["hook", "install"], "Install loom-vcs's hooks into a harness's user config"),
];
