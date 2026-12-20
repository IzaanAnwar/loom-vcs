//! The git commands loom-vcs does not have, and `help git`, which prints the map.
//!
//! A dropped command exits 2 `dropped-command` with `next: help git <command>`, a read-only step that is right
//! whatever the line meant. No argument is read: a git line carries an intent and the state of a copy that no single
//! step can honour, so the map never guesses one.

use clap::{Arg, ArgMatches};
use loom_vcs_core::rule::{Failure, Next, Rule};
use serde_json::{Value, json};

use super::{Command, Context, Outcome};

pub const COMMANDS: &[Command] = &[Command::new(
    &["help", "git"],
    "Show what replaces each git command",
    |command| command.arg(Arg::new("command").value_name("COMMAND").help("Show only this git command")),
    help_git,
)];

struct Dropped {
    git: &'static str,
    /// The replacements as a person reads them.
    instead: &'static str,
    why: &'static str,
}

const DROPPED: &[Dropped] = &[
    Dropped {
        git: "push",
        instead: "publish",
        why: "publish names the branch once, leases the push and opens or updates the pull request",
    },
    Dropped {
        git: "pull",
        instead: "sync, then update",
        why: "sync fetches, lands what merged and restacks; update then brings the files",
    },
    Dropped { git: "fetch", instead: "sync", why: "sync fetches, lands what merged and restacks" },
    Dropped {
        git: "add",
        instead: "commit",
        why: "there is no index: every edit is saved, and commit records all of them",
    },
    Dropped {
        git: "checkout",
        instead: "restore, or copy new",
        why: "each piece of work gets its own copy, so there is nothing to switch; restore takes files from a revision",
    },
    Dropped {
        git: "switch",
        instead: "copy new",
        why: "each piece of work gets its own copy; there is nothing to switch",
    },
    Dropped {
        git: "worktree",
        instead: "copy new, copy list",
        why: "copies are loom-vcs's worktrees, made from a seed in about a second",
    },
    Dropped {
        git: "stash",
        instead: "copy new",
        why: "work in progress is always saved in its change; start other work in another copy",
    },
    Dropped {
        git: "branch",
        instead: "status, or copy new",
        why: "a branch is named once, at publish; status lists each change's branch",
    },
    Dropped {
        git: "rebase",
        instead: "sync, or move",
        why: "sync restacks onto the base; move puts a change and those above it onto another",
    },
    Dropped {
        git: "cherry-pick",
        instead: "restore --from --base",
        why: "restore applies another change's own diff to the working change",
    },
    Dropped {
        git: "merge",
        instead: "sync, or new with several parents",
        why: "catching up with trunk is sync, which restacks without a merge commit",
    },
    Dropped {
        git: "reset",
        instead: "restore, undo or status",
        why: "restore discards edits, undo reverts an operation, and there is no index to unstage from",
    },
];

/// The refusal for a git command loom-vcs dropped, if `words` names one. `words` are the command line after the
/// global flags.
pub fn dropped(words: &[String]) -> Option<Failure> {
    let command = words.first()?;
    let entry = DROPPED.iter().find(|d| d.git == command)?;
    let message = format!(
        "loom-vcs has no `git {command}`: {}; help git {command} says what to run for what you meant",
        entry.why
    );
    Some(Failure::new(Rule::DroppedCommand, message).with_next(Next::loom_vcs(&["help", "git", command])))
}

/// Every git command this map drops.
pub fn dropped_commands() -> impl Iterator<Item = &'static str> {
    DROPPED.iter().map(|d| d.git)
}

/// `help git` prints every dropped command; `help git <command>` prints that one.
fn help_git(_: &Context, args: &ArgMatches) -> Result<Outcome, Failure> {
    let asked = args.get_one::<String>("command");
    let rows: Vec<&Dropped> = DROPPED.iter().filter(|d| asked.is_none_or(|command| d.git == command)).collect();
    if let (Some(command), []) = (asked, rows.as_slice()) {
        return Err(Failure::new(Rule::Usage, format!("`git {command}` is not in the map; loom-vcs may have it")));
    }
    let width = rows.iter().map(|d| d.git.len()).max().unwrap_or(0);
    let human = rows.iter().map(|d| format!("git {:width$}  loom-vcs {}\n    {}\n", d.git, d.instead, d.why)).collect();
    let mut data = serde_json::Map::new();
    let rows = rows.iter().map(|d| json!({"git": d.git, "instead": d.instead, "why": d.why})).collect::<Vec<Value>>();
    data.insert("commands".to_owned(), Value::Array(rows));
    Ok(Outcome { data, human, ..Outcome::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn no_argument_changes_the_answer_to_a_dropped_verb() {
        let lines: &[&[&str]] = &[
            &[],
            &["--dry-run"],
            &["origin", "--delete", "x"],
            &["-b", "fix"],
            &["--", "-odd.rs"],
            &["HEAD~1", "--", "a.rs"],
            &["origin", "main"],
        ];
        for verb in dropped_commands() {
            for args in lines {
                let line: Vec<String> = std::iter::once(verb).chain(args.iter().copied()).map(str::to_owned).collect();
                let failure = dropped(&line).expect(verb);
                assert_eq!(failure.next, [Next::loom_vcs(&["help", "git", verb])], "{line:?}");
            }
        }
    }

    #[test]
    fn commands_loom_vcs_has_are_not_dropped() {
        for line in ["commit -m done", "commit --amend", "commit -- --amend", "new", "status", "move @ --onto trunk"] {
            assert!(dropped(&words(line)).is_none(), "{line}");
        }
    }
}
