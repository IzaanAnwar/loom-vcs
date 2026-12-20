//! The flags every command takes. `-C` and `--copy` say where a command runs, so they go before it, as git's `-C`
//! does; after a command, git's own `-C` (`commit -C <commit>`, `diff -C`) is that command's flag, never a location.
//! The rest go before or after.

use std::path::PathBuf;

use clap::{Arg, ArgAction, ArgMatches};

/// The global flags as parsed. `--json` is read before parsing instead, so even a line that does not parse answers in
/// JSON when asked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Globals {
    /// `-C`: run as if started in this directory.
    pub dir: Option<PathBuf>,
    /// `--copy`: run on this copy of the store. On another session's copy a command reads and never saves.
    pub copy: Option<String>,
    /// `--at-op`: read the store as it was after this operation. Past states are read-only.
    pub at_op: Option<String>,
    /// `--no-update`: leave the copy's files as they are after a tree-changing command.
    pub no_update: bool,
    pub quiet: bool,
}

pub fn args() -> [Arg; 6] {
    [
        Arg::new("json").long("json").global(true).action(ArgAction::SetTrue).help("Print one JSON object"),
        Arg::new("dir").short('C').value_name("DIR").help("Run as if started in DIR; before the command"),
        Arg::new("copy").long("copy").value_name("NAME").help("Run on another copy of the store; before the command"),
        Arg::new("at-op").long("at-op").global(true).value_name("OP").help("Read the store as it was after OP"),
        Arg::new("no-update")
            .long("no-update")
            .global(true)
            .action(ArgAction::SetTrue)
            .help("Leave the files as they are after a tree-changing command"),
        Arg::new("quiet").short('q').long("quiet").global(true).action(ArgAction::SetTrue).help("Print less"),
    ]
}

impl Globals {
    pub fn from_matches(matches: &ArgMatches) -> Self {
        Self {
            dir: matches.get_one::<String>("dir").map(PathBuf::from),
            copy: matches.get_one::<String>("copy").cloned(),
            at_op: matches.get_one::<String>("at-op").cloned(),
            no_update: matches.get_flag("no-update"),
            quiet: matches.get_flag("quiet"),
        }
    }
}

/// A command line read before parsing, to catch a git verb that parsing would reject, and to know whether to answer in
/// JSON when parsing fails.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Line {
    /// The line without the global flags: the command's words and its own arguments.
    pub words: Vec<String>,
    pub json: bool,
    /// `-C` and `--copy` as given before the command, each with its value.
    pub location: Vec<String>,
}

/// Reads a command line's global flags.
///
/// In a group of short flags, the global `-q` and `-C` are taken from its front, as `-qC DIR` or `-qm`; after a
/// command's own flag the rest may be that flag's value, which only the command's parser can tell.
pub fn strip(argv: &[String]) -> Line {
    let mut line = Line::default();
    let mut args = argv.iter();
    while let Some(arg) = args.next() {
        let before_command = line.words.is_empty();
        match arg.as_str() {
            "--" => {
                line.words.push(arg.clone());
                line.words.extend(args.by_ref().cloned());
            }
            "--json" => line.json = true,
            "--no-update" | "-q" | "--quiet" => {}
            "--at-op" => {
                args.next();
            }
            "--copy" if before_command => {
                line.location.push(arg.clone());
                line.location.extend(args.next().cloned());
            }
            joined if joined.starts_with("--at-op=") => {}
            joined if before_command && joined.starts_with("--copy=") => line.location.push(arg.clone()),
            short if short.starts_with('-') && !short.starts_with("--") && short.len() > 1 => {
                let rest = short[1..].trim_start_matches('q');
                match rest.strip_prefix('C').filter(|_| before_command) {
                    Some(dir) => {
                        line.location.push(format!("-C{dir}"));
                        if dir.is_empty() {
                            line.location.extend(args.next().cloned());
                        }
                    }
                    None if rest.is_empty() => {}
                    None => line.words.push(format!("-{rest}")),
                }
            }
            _ => line.words.push(arg.clone()),
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_line(line: &str) -> Line {
        strip(&line.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }

    #[test]
    fn stripping_leaves_the_command_and_its_own_arguments() {
        let line = strip_line("-C /r --json push --copy=a origin -q --at-op x main");
        assert_eq!(line.words, ["push", "--copy=a", "origin", "main"]);
        assert_eq!(line.location, ["-C", "/r"]);
        assert!(line.json);
        assert_eq!(strip_line("-C/r commit --amend").words, ["commit", "--amend"]);
        assert_eq!(strip_line("commit -- --json").words, ["commit", "--", "--json"]);
        assert!(!strip_line("commit -- --json").json);
    }

    #[test]
    fn global_short_flags_come_off_the_front_of_a_group() {
        assert_eq!(strip_line("-qC /r push origin").words, ["push", "origin"]);
        assert_eq!(strip_line("-qC/r push").words, ["push"]);
        assert_eq!(strip_line("commit -qam x").words, ["commit", "-am", "x"]);
        assert_eq!(strip_line("commit -mq").words, ["commit", "-mq"]);
        assert_eq!(strip_line("-q -C /r status -").words, ["status", "-"]);
    }

    #[test]
    fn location_flags_are_read_before_the_command_only_and_kept_as_given() {
        let line = strip_line("-qC /a --copy t --copy=u -C/b push -C c --copy d");
        assert_eq!(line.location, ["-C", "/a", "--copy", "t", "--copy=u", "-C/b"]);
        assert_eq!(line.words, ["push", "-C", "c", "--copy", "d"]);
        assert_eq!(strip_line("commit -qC HEAD").words, ["commit", "-C", "HEAD"]);
    }
}
