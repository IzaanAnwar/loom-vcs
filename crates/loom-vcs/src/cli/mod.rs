//! From a command line to a reply: global flags, the git map, the owner gate, the retired-folder gate, the command,
//! and the envelope's shared fields.

mod bug;
mod clock;
mod globals;
mod hook_mode;
mod output;

pub use self::globals::Globals;
use self::globals::Line;
pub use self::output::Printed;
pub(crate) use self::output::quoted;

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::SystemTime;

use clap::ArgMatches;
use clap::error::ErrorKind;
use loom_vcs_core::locate::Locate;
use loom_vcs_core::rule::{Failure, Next, Rule};
use serde_json::Value;

use self::output::Reply;
use crate::commands::git_map::{self, Offered};
use crate::commands::{Command, Context, Hook, Outcome, OwnerOnly, find, named};
use crate::facts::{self, Facts};

/// What a run needs from the process around it.
pub struct Env {
    pub locate: Box<dyn Locate>,
    /// Where bug reports go; `None` when there is nowhere to write one.
    pub reports: Option<PathBuf>,
    pub now: fn() -> Result<SystemTime, Failure>,
}

impl Env {
    pub fn from_process() -> Self {
        Self { locate: facts::locator(), reports: bug::reports_dir(), now: clock::now }
    }
}

/// Runs the process's arguments, refusing any that is not UTF-8: no path or name loom-vcs takes is guessed at.
pub fn run_os(commands: &[&Command], argv: Vec<OsString>, env: &Env) -> Printed {
    let lossy: Vec<String> = argv.iter().map(|arg| arg.to_string_lossy().into_owned()).collect();
    match argv.into_iter().map(OsString::into_string).collect::<Result<Vec<_>, _>>() {
        Ok(argv) => run(commands, &argv, env),
        Err(arg) => {
            let line = globals::strip(&lossy);
            let failure = Failure::new(Rule::Usage, format!("an argument is not UTF-8: {}", arg.display()));
            respond(commands, &line.words, Ran::unparsed(Err(failure)), None, line.json)
        }
    }
}

/// Runs one command line, without the program's name, and returns what to print.
///
/// `--json` anywhere before `--` asks for the JSON object, even on a line that does not parse, so a caller that asked
/// for it always gets one.
pub fn run(commands: &[&Command], argv: &[String], env: &Env) -> Printed {
    let line = globals::strip(argv);
    let words = &line.words;
    let (ran, panic) = match bug::catch(|| execute(commands, argv, &line, env)) {
        Ok(ran) => (ran, None),
        Err(panic) => (Ran::unparsed(Err(Failure::new(Rule::Bug, "loom-vcs hit a bug"))), Some(panic)),
    };
    let report = match &ran.result {
        Err(failure) if failure.rule == Rule::Bug => {
            let now = (env.now)().unwrap_or(SystemTime::UNIX_EPOCH);
            let text = panic.as_deref().unwrap_or(&failure.message);
            let command = named(commands, words).map_or_else(|| "(none)".to_owned(), Command::name);
            env.reports.as_deref().and_then(|dir| bug::report(dir, now, &command, text))
        }
        _ => None,
    };
    respond(commands, words, ran, report, line.json)
}

/// What to print for a run: a hook's answer when a hook failed, else the reply.
fn respond(commands: &[&Command], words: &[String], ran: Ran, report: Option<PathBuf>, json: bool) -> Printed {
    let quiet = ran.globals.as_ref().is_some_and(|g| g.quiet);
    let result = match (named(commands, words).and_then(|command| command.hook), ran.result) {
        (Some(Hook::PreTool), Err(failure)) => {
            return match ran.retired {
                Some(retired) => hook_mode::deny(retired.copy.as_deref()),
                None => hook_mode::no_decision(&failure, report.as_deref()),
            };
        }
        (Some(Hook::Event), Err(failure)) => Ok(hook_mode::warned(failure, report.as_deref())),
        (_, result) => result,
    };
    Reply { result, facts: ran.facts, report, intents: ran.intents }.print(json, quiet)
}

struct Ran {
    result: Result<Outcome, Failure>,
    facts: Facts,
    /// `None` when the command line did not parse.
    globals: Option<Globals>,
    /// Set when the run was in a folder an update retired, or in a current directory that no longer exists.
    retired: Option<Retired>,
    /// What a git verb may mean, for a dropped verb or a shared one whose line did not parse.
    intents: Vec<Offered>,
}

struct Retired {
    /// The copy's live folder, when the retired folder is still there to say which copy it was.
    copy: Option<PathBuf>,
}

impl Ran {
    fn unparsed(result: Result<Outcome, Failure>) -> Self {
        Self { result, facts: Facts::default(), globals: None, retired: None, intents: Vec::new() }
    }
}

fn execute(commands: &[&Command], argv: &[String], line: &Line, env: &Env) -> Ran {
    let words = &line.words;
    if let Some(dropped) = words.first().and_then(|verb| git_map::dropped(commands, verb, &line.location)) {
        return Ran { intents: dropped.intents, ..Ran::unparsed(Err(dropped.failure)) };
    }
    let matches = match parse(commands, argv) {
        Ok(Parsed::Command(matches)) => matches,
        Ok(Parsed::Help(help)) => return Ran::unparsed(Ok(answer("help", help))),
        Ok(Parsed::Version(version)) => return Ran::unparsed(Ok(answer("version", version))),
        Err(failure) => {
            let refusal = git_map::unparsed(commands, words, &line.location, failure);
            return Ran { intents: refusal.intents, ..Ran::unparsed(Err(refusal.failure)) };
        }
    };
    let globals = Globals::from_matches(&matches);
    let (command, args) = matched(commands, &matches);
    let ctx = match owner_gate(command, words).map_or_else(|| context(command, &globals, env), Err) {
        Ok(ctx) => ctx,
        Err(failure) => {
            let retired = (failure.rule == Rule::CwdRetired).then_some(Retired { copy: None });
            return Ran { globals: Some(globals), retired, ..Ran::unparsed(Err(failure)) };
        }
    };
    let retired =
        ctx.located.as_ref().filter(|l| l.retired.is_some()).map(|l| Retired { copy: Some(l.folder.clone()) });
    let result = retired_gate(command, &ctx).map_or_else(|| (command.run)(&ctx, args), Err);
    Ran { result, facts: Facts::collect(&ctx), globals: Some(globals), retired, intents: Vec::new() }
}

/// The command a `loom-vcs` line names, if this build would run it: the line parses, names no dropped git verb, and
/// is not one only the owner can take. Else why not, by rule.
pub fn runnable<'a>(commands: &[&'a Command], argv: &[String]) -> Result<&'a Command, String> {
    let refused = |failure: Failure| format!("{}: {}", failure.rule.name(), failure.message);
    let line = globals::strip(argv);
    if let Some(dropped) = line.words.first().and_then(|verb| git_map::dropped(commands, verb, &line.location)) {
        return Err(refused(dropped.failure));
    }
    let command = match parse(commands, argv).map_err(refused)? {
        Parsed::Command(matches) => {
            let path = matched(commands, &matches).0.path;
            find(commands, path).expect("the tree holds only registered commands")
        }
        Parsed::Help(_) | Parsed::Version(_) => return Err("it asks for help".to_owned()),
    };
    match owner_gate(command, &line.words) {
        Some(failure) => Err(refused(failure)),
        None => Ok(command),
    }
}

enum Parsed {
    Command(ArgMatches),
    /// `--help`, or `help [<command>]`, answered with the text.
    Help(String),
    /// `--version`.
    Version(String),
}

fn parse(commands: &[&Command], argv: &[String]) -> Result<Parsed, Failure> {
    let asked = help_asked(commands, argv);
    let line = std::iter::once("loom-vcs").chain(asked.as_deref().unwrap_or(argv).iter().map(String::as_str));
    match tree(commands).try_get_matches_from(line) {
        Ok(matches) => Ok(Parsed::Command(matches)),
        Err(err) if err.kind() == ErrorKind::DisplayHelp => Ok(Parsed::Help(err.render().to_string())),
        Err(err) if err.kind() == ErrorKind::DisplayVersion => {
            Ok(Parsed::Version(env!("CARGO_PKG_VERSION").to_owned()))
        }
        Err(err) => {
            let text = err.render().to_string();
            let mut lines = text.lines();
            let first = lines.next().unwrap_or_default().trim_start_matches("error: ");
            let tips = lines.map(str::trim).filter(|line| line.starts_with("tip: "));
            Err(Failure::new(Rule::Usage, std::iter::once(first).chain(tips).collect::<Vec<_>>().join("; ")))
        }
    }
}

/// `help` and `help <command>` as `--help` and `<command> --help`; `help git [<command>]` is a command of its own.
fn help_asked(commands: &[&Command], argv: &[String]) -> Option<Vec<String>> {
    let line = globals::strip(argv);
    let words: Vec<&str> = line.words.iter().map(String::as_str).collect();
    if words.first() != Some(&"help") || named(commands, &words).is_some() {
        return None;
    }
    let at = argv.iter().position(|arg| arg == "help")?;
    Some([&argv[..at], &argv[at + 1..], &["--help".to_owned()]].concat())
}

/// A line answered without running a command, as `--help` or `--version`.
fn answer(key: &str, text: String) -> Outcome {
    let human = if key == "version" { format!("loom-vcs {text}\n") } else { text.clone() };
    let mut outcome = Outcome { human, ..Outcome::default() };
    outcome.data.insert(key.to_owned(), Value::String(text));
    outcome
}

/// The command tree: each command under its words, with the global flags everywhere.
fn tree(commands: &[&Command]) -> clap::Command {
    let root = clap::Command::new("loom-vcs")
        .about("Version control for people and agents working at once")
        .args(globals::args())
        .version(env!("CARGO_PKG_VERSION"))
        .disable_help_subcommand(true)
        .subcommand_required(true);
    branch(commands, &[], root)
}

fn branch(commands: &[&Command], prefix: &[&'static str], mut node: clap::Command) -> clap::Command {
    let mut names: Vec<&'static str> = Vec::new();
    for command in commands {
        if command.path.len() > prefix.len() && command.path.starts_with(prefix) {
            let name = command.path[prefix.len()];
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    for name in names {
        let path = [prefix, &[name]].concat();
        let child = match find(commands, &path) {
            Some(command) => (command.args)(clap::Command::new(name).about(command.about)),
            None => {
                let below = commands.iter().filter(|c| c.path.starts_with(&path)).map(|c| c.path[path.len()]);
                clap::Command::new(name).about(below.collect::<Vec<_>>().join(", ")).subcommand_required(true)
            }
        };
        node = node.subcommand(branch(commands, &path, child));
    }
    node
}

/// The command the parsed line names, and its own arguments.
fn matched<'a>(commands: &[&'a Command], matches: &'a ArgMatches) -> (&'a Command, &'a ArgMatches) {
    let mut path = Vec::new();
    let mut args = matches;
    while let Some((name, sub)) = args.subcommand() {
        path.push(name);
        args = sub;
    }
    (find(commands, &path).expect("the tree holds only registered commands"), args)
}

/// Owner-only commands need the owner present at this machine. This build has no presence check, so they refuse;
/// there is no flag that skips the check.
fn owner_gate(command: &Command, words: &[String]) -> Option<Failure> {
    let needed = match command.owner_only {
        OwnerOnly::Never => return None,
        OwnerOnly::Always => format!("`{}`", command.name()),
        OwnerOnly::WithFlag(flag) => {
            let given = words.iter().take_while(|w| *w != "--").any(|w| w == flag);
            if !given {
                return None;
            }
            format!("`{} {flag}`", command.name())
        }
    };
    Some(Failure::new(
        Rule::NotOwner,
        format!("{needed} needs the owner present at this machine, and this build cannot check that"),
    ))
}

fn context(command: &Command, globals: &Globals, env: &Env) -> Result<Context, Failure> {
    let cwd = std::env::current_dir().map_err(|_| gone_cwd());
    let dir = match &globals.dir {
        Some(dir) if dir.is_absolute() => dir.clone(),
        Some(dir) => cwd?.join(dir),
        None => cwd?,
    };
    let located = env.locate.locate(&dir, globals.copy.as_deref())?;
    Ok(Context { command: command.name(), globals: globals.clone(), dir, located, now: (env.now)()? })
}

/// A current directory that no longer exists is most often a retired folder that was pruned, so it is answered as
/// one; with no copy to name, the message says where to go instead.
fn gone_cwd() -> Failure {
    Failure::new(Rule::CwdRetired, "the current directory no longer exists; cd into the copy, or pass -C")
}

/// A folder an update retired holds the copy's old files. Running there would act on what the person no longer
/// sees, so only commands that read or capture it run. The rule applies to where `-C` or `--copy` resolved, so a
/// wrapper that always passes `-C "$PWD"` keeps it, and `--copy` naming the copy reaches its live folder.
fn retired_gate(command: &Command, ctx: &Context) -> Option<Failure> {
    let located = ctx.located.as_ref().filter(|located| located.retired.is_some())?;
    if command.from_retired {
        return None;
    }
    let message =
        format!("this folder is an older folder of copy `{}`, retired by an update; run from the copy", located.copy);
    Some(Failure::new(Rule::CwdRetired, message).with_next(Next::Cd(located.folder.clone())))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::ffi::OsStringExt;

    use super::*;
    use crate::commands;

    #[test]
    fn an_argument_that_is_not_utf8_is_refused_in_json_only_when_json_was_asked_for_before_the_separator() {
        let env = Env::from_process();
        let line = |args: &[&str]| {
            let mut argv: Vec<OsString> = args.iter().map(OsString::from).collect();
            argv.push(OsString::from_vec(vec![0xff]));
            run_os(&commands::registry(), argv, &env)
        };
        let printed = line(&["-q", "status", "--json"]);
        assert_eq!(printed.code, 2);
        assert!(printed.stdout.contains(r#""rule":"usage""#), "{printed:?}");
        let printed = line(&["status", "--", "--json"]);
        assert_eq!((printed.code, printed.stdout.as_str()), (2, ""));
    }

    #[test]
    fn a_hook_given_an_argument_that_is_not_utf8_still_exits_0() {
        let env = Env::from_process();
        let line = |path: &[&str]| {
            let mut argv: Vec<OsString> = path.iter().map(OsString::from).collect();
            argv.extend([OsString::from("--json"), OsString::from_vec(vec![0xff])]);
            run_os(&commands::registry(), argv, &env)
        };
        let pre_tool = line(&["hook", "pre-tool"]);
        assert_eq!((pre_tool.code, pre_tool.stdout.as_str()), (0, ""), "{pre_tool:?}");
        let stop = line(&["hook", "stop"]);
        assert_eq!(stop.code, 0, "{stop:?}");
        assert!(stop.stdout.contains(r#""warning":"hook-failed""#), "{stop:?}");
    }
}
