//! The flags every command takes, before or after its name.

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
        Arg::new("dir").short('C').global(true).value_name("DIR").help("Run as if started in DIR"),
        Arg::new("copy").long("copy").global(true).value_name("NAME").help("Run on another copy of the store"),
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

/// The command line without the global flags: the command's words and its own arguments. Read before parsing, to
/// catch git commands that parsing would reject, and to know whether to answer in JSON when parsing fails.
pub fn strip(argv: &[String]) -> (Vec<String>, bool) {
    let mut words = Vec::new();
    let mut json = false;
    let mut args = argv.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                words.push(arg.clone());
                words.extend(args.by_ref().cloned());
            }
            "--json" => json = true,
            "--no-update" | "-q" | "--quiet" => {}
            "-C" | "--copy" | "--at-op" => {
                args.next();
            }
            joined if joined.starts_with("-C") || joined.starts_with("--copy=") || joined.starts_with("--at-op=") => {}
            _ => words.push(arg.clone()),
        }
    }
    (words, json)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_line(line: &str) -> (Vec<String>, bool) {
        strip(&line.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }

    #[test]
    fn stripping_leaves_the_command_and_its_own_arguments() {
        let (words, json) = strip_line("-C /r --json push --copy=a origin -q --at-op x main");
        assert_eq!(words, ["push", "origin", "main"]);
        assert!(json);
        assert_eq!(strip_line("-C/r commit --amend").0, ["commit", "--amend"]);
        assert_eq!(strip_line("commit -- --json").0, ["commit", "--", "--json"]);
        assert!(!strip_line("commit -- --json").1);
    }
}
