//! The git map: what loom-vcs answers for each git verb, and `help git`, which prints it.
//!
//! A git verb's kind comes from the registry. A verb loom-vcs registers too is shared, and runs as loom-vcs's own.
//! Any other is dropped: it exits 2 `dropped-command` with `next: help git <verb>`, a read-only step that is right
//! whatever the line meant. No argument is read: a git line carries an intent and the state of a copy that no single
//! step can honour, so the map never guesses one.

use clap::{Arg, ArgMatches};
use loom_vcs_core::rule::{Failure, Next, Rule};
use serde_json::{Value, json};

use super::{Command, Context, Outcome};

pub const COMMANDS: &[Command] = &[Command::new(
    &["help", "git"],
    "Show what each git command may mean here, and what to run",
    |command| command.arg(Arg::new("verb").value_name("VERB").help("Show only this git verb")),
    help_git,
)];

/// The git verbs the map answers for: those people and agents type, not only git's own porcelain.
const GIT_VERBS: &[&str] = &[
    "status",
    "diff",
    "log",
    "show",
    "add",
    "rm",
    "mv",
    "commit",
    "restore",
    "checkout",
    "switch",
    "branch",
    "stash",
    "merge",
    "rebase",
    "cherry-pick",
    "reset",
    "revert",
    "push",
    "pull",
    "fetch",
    "clone",
    "init",
    "tag",
    "worktree",
    "clean",
    "blame",
    "reflog",
    "rev-parse",
    "ls-files",
    "remote",
    "config",
    "gc",
];

/// What a git verb is in this build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// loom-vcs registers it too, and runs it as its own.
    Shared,
    /// loom-vcs does not have it.
    Dropped,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Shared => "shared",
            Kind::Dropped => "dropped",
        }
    }
}

/// A git verb's kind in this build, or `None` for a word that is not a git verb. A verb moves from dropped to shared
/// when its command is registered, with no list to edit.
pub fn kind(commands: &[&Command], verb: &str) -> Option<Kind> {
    GIT_VERBS.contains(&verb).then(|| if registered(commands, verb) { Kind::Shared } else { Kind::Dropped })
}

fn registered(commands: &[&Command], word: &str) -> bool {
    commands.iter().any(|command| command.path.first() == Some(&word))
}

/// The refusal for a dropped git verb, if `words` start with one. `words` are the command line after the global flags.
pub fn dropped(commands: &[&Command], words: &[String]) -> Option<Failure> {
    let verb = words.first()?;
    (kind(commands, verb)? == Kind::Dropped).then(|| {
        let message = format!("loom-vcs has no `git {verb}`; help git {verb} lists what to run for what you meant");
        Failure::new(Rule::DroppedCommand, message).with_next(Next::loom_vcs(&["help", "git", verb]))
    })
}

/// A line that did not parse. A first word that is neither a command nor a git verb may be a git habit the map does not
/// list, so the message names `help git` after clap's own suggestion.
pub fn unparsed(commands: &[&Command], words: &[String], failure: Failure) -> Failure {
    match words.first() {
        Some(word) if !word.starts_with('-') && !registered(commands, word) && kind(commands, word).is_none() => {
            Failure { message: format!("{}; for a git command, see loom-vcs help git", failure.message), ..failure }
        }
        _ => failure,
    }
}

/// `help git` lists every git verb and its kind; `help git <verb>` that verb.
fn help_git(_: &Context, args: &ArgMatches) -> Result<Outcome, Failure> {
    let commands = super::registry();
    let asked = args.get_one::<String>("verb");
    let verbs: Vec<&str> = GIT_VERBS.iter().copied().filter(|verb| asked.is_none_or(|asked| verb == asked)).collect();
    if let (Some(verb), []) = (asked, verbs.as_slice()) {
        return Err(Failure::new(Rule::Usage, format!("`git {verb}` is not in the map"))
            .with_next(Next::loom_vcs(&["help", "git"])));
    }
    let kinds: Vec<(&str, Kind)> =
        verbs.iter().map(|verb| (*verb, kind(&commands, verb).expect("a git verb"))).collect();
    let human = kinds.iter().map(|(verb, kind)| format!("git {verb}: {}\n", kind.name())).collect();
    let rows = kinds.iter().map(|(verb, kind)| json!({"verb": verb, "kind": kind.name()})).collect::<Vec<Value>>();
    let mut data = serde_json::Map::new();
    data.insert("verbs".to_owned(), Value::Array(rows));
    Ok(Outcome { data, human, ..Outcome::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::registry;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn a_git_verb_loom_vcs_registers_is_shared_and_every_other_is_dropped() {
        let commands = registry();
        let shared: Vec<&str> =
            GIT_VERBS.iter().copied().filter(|verb| kind(&commands, verb) == Some(Kind::Shared)).collect();
        assert_eq!(shared, ["status", "diff", "log", "show", "commit", "restore", "revert", "clone", "gc"]);
        assert_eq!(kind(&commands, "publish"), None);
        assert_eq!(kind(&commands, "pubish"), None);
    }

    #[test]
    fn no_argument_changes_the_answer_to_a_dropped_verb() {
        let commands = registry();
        let lines: &[&[&str]] = &[
            &[],
            &["--dry-run"],
            &["origin", "--delete", "x"],
            &["-b", "fix"],
            &["--", "-odd.rs"],
            &["HEAD~1", "--", "a.rs"],
            &["origin", "main"],
        ];
        for verb in GIT_VERBS.iter().filter(|verb| kind(&commands, verb) == Some(Kind::Dropped)) {
            for args in lines {
                let line: Vec<String> = std::iter::once(*verb).chain(args.iter().copied()).map(str::to_owned).collect();
                let failure = dropped(&commands, &line).expect(verb);
                assert_eq!(failure.next, [Next::loom_vcs(&["help", "git", verb])], "{line:?}");
            }
        }
    }

    #[test]
    fn commands_loom_vcs_has_are_not_dropped() {
        let commands = registry();
        for line in ["commit -m done", "commit --amend", "commit -- --amend", "new", "status", "move @ --onto trunk"] {
            assert!(dropped(&commands, &words(line)).is_none(), "{line}");
        }
    }
}
