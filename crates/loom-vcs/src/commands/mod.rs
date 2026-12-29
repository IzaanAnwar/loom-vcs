//! Every command, as one table built from each group's own `COMMANDS`. A group owns its file, so adding or building a
//! command never edits another group's.

mod abandon;
mod backup;
mod clone;
mod copy;
mod describe;
mod diff;
mod gc;
pub mod git_map;
mod hook;
mod log;
mod r#move;
mod op_log;
mod publish;
mod resolve;
mod restore;
mod revert;
mod save;
mod seed;
mod shell_init;
mod show;
mod status;
mod sync;
mod undo;
mod update;

use std::path::PathBuf;
use std::time::SystemTime;

use clap::ArgMatches;
use loom_vcs_core::locate::Located;
use loom_vcs_core::rule::{Alternative, Failure, Next, Rule, Warning};
use serde_json::{Map, Value};

use crate::cli::Globals;

/// One command: where it sits in the command tree, its arguments, and what it does.
pub struct Command {
    /// The words that name it, as `["copy", "new"]`.
    pub path: &'static [&'static str],
    pub about: &'static str,
    /// Adds the command's own arguments; the global flags are added for every command.
    pub args: fn(clap::Command) -> clap::Command,
    pub run: fn(&Context, &ArgMatches) -> Result<Outcome, Failure>,
    pub owner_only: OwnerOnly,
    /// Runs from a folder an update retired. Every other command refuses there and names the copy.
    pub from_retired: bool,
    /// Set for the commands a harness calls around each tool call. Only they read stdin, the harness's JSON.
    pub hook: Option<Hook>,
}

/// How a harness hook answers. A hook never fails the tool call: a harness reads a non-zero exit as "block the call"
/// or "ignore the hook", so whatever stops a hook (a bad line, a store it cannot find, a bug) still exits 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// Before a tool call. One that cannot decide denies the call with the reason, never allows it silently.
    PreTool,
    /// Any other point in a session. One that cannot run exits 0 with a `hook-failed` warning.
    Event,
}

/// When a command needs the owner present at this machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerOnly {
    Never,
    Always,
    /// Only when given this flag, as `abandon --force`.
    WithFlag(&'static str),
}

impl Command {
    pub const fn new(
        path: &'static [&'static str],
        about: &'static str,
        args: fn(clap::Command) -> clap::Command,
        run: fn(&Context, &ArgMatches) -> Result<Outcome, Failure>,
    ) -> Self {
        Self { path, about, args, run, owner_only: OwnerOnly::Never, from_retired: false, hook: None }
    }

    /// A command whose work is not built yet: it takes any arguments and refuses with `not-built`, so the tree, the
    /// git map and every `next` already name it.
    pub const fn not_built(path: &'static [&'static str], about: &'static str) -> Self {
        Self::new(path, about, any_args, refuse_not_built)
    }

    pub fn name(&self) -> String {
        self.path.join(" ")
    }
}

fn any_args(command: clap::Command) -> clap::Command {
    command.arg(clap::Arg::new("args").num_args(0..).allow_hyphen_values(true).trailing_var_arg(true))
}

fn refuse_not_built(ctx: &Context, _: &ArgMatches) -> Result<Outcome, Failure> {
    Err(Failure::new(Rule::NotBuilt, format!("`{}` is not built yet", ctx.command)))
}

/// What a command runs with.
pub struct Context {
    /// The command's name, as `copy new`.
    pub command: String,
    pub globals: Globals,
    /// The directory it runs in: `-C`, or the process's.
    pub dir: PathBuf,
    pub located: Option<Located>,
    pub now: SystemTime,
}

/// What a command that succeeded reports.
#[derive(Debug, Default)]
pub struct Outcome {
    /// The operation it wrote, if it wrote one.
    pub op: Option<String>,
    /// The command's own fields, checked against its schema.
    pub data: Map<String, Value>,
    /// What a person reads instead of `data`.
    pub human: String,
    pub warnings: Vec<Warning>,
    /// Steps to run, in order.
    pub next: Vec<Next>,
    /// Ways forward to choose between.
    pub options: Vec<Alternative>,
}

/// Every command of this build.
pub fn registry() -> Vec<&'static Command> {
    [
        clone::COMMANDS,
        copy::COMMANDS,
        update::COMMANDS,
        seed::COMMANDS,
        hook::COMMANDS,
        save::COMMANDS,
        shell_init::COMMANDS,
        publish::COMMANDS,
        sync::COMMANDS,
        status::COMMANDS,
        diff::COMMANDS,
        log::COMMANDS,
        show::COMMANDS,
        describe::COMMANDS,
        op_log::COMMANDS,
        restore::COMMANDS,
        revert::COMMANDS,
        abandon::COMMANDS,
        r#move::COMMANDS,
        resolve::COMMANDS,
        backup::COMMANDS,
        undo::COMMANDS,
        gc::COMMANDS,
        git_map::COMMANDS,
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The command these words name exactly, if any.
pub fn find<'a>(commands: &[&'a Command], words: &[&str]) -> Option<&'a Command> {
    commands.iter().copied().find(|command| command.path == words)
}

/// The command a line names: the longest run of its leading words, before any flag, that is a command.
pub fn named<'a, S: AsRef<str>>(commands: &[&'a Command], line: &[S]) -> Option<&'a Command> {
    let words: Vec<&str> = line.iter().map(AsRef::as_ref).take_while(|word| !word.starts_with('-')).collect();
    (1..=words.len()).rev().find_map(|n| find(commands, &words[..n]))
}
