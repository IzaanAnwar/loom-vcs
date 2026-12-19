//! The git commands loom-vcs does not have, each with what replaces it, and `help git`, which prints the map.
//!
//! A dropped command exits 2 `dropped-command` with its replacement in `next`, filled from the arguments given where
//! git's meaning is plain, so an agent that types git out of habit gets a command it can run.

use clap::ArgMatches;
use loom_vcs_core::rule::{Alternative, Failure, Next, Rule};
use serde_json::{Value, json};

use super::{Command, Context, Outcome};

pub const COMMANDS: &[Command] =
    &[Command::new(&["help", "git"], "Show what replaces each git command", |command| command, help_git)];

struct Dropped {
    git: &'static str,
    /// The replacement as a person reads it, with placeholders for arguments.
    instead: &'static str,
    why: &'static str,
    /// The replacement, from the arguments that followed the git command.
    replace: fn(&[String]) -> Replacement,
}

/// What replaces one use of a git command: steps that all run, or ways to choose between, and a note when this use
/// needs more than the command's general reason.
#[derive(Debug, Default, PartialEq, Eq)]
struct Replacement {
    next: Vec<Next>,
    options: Vec<Alternative>,
    note: Option<String>,
}

impl Replacement {
    fn steps(steps: &[&[&str]]) -> Self {
        Self { next: steps.iter().map(|args| Next::loom_vcs(args)).collect(), ..Self::default() }
    }

    fn noted(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }
}

const DROPPED: &[Dropped] = &[
    Dropped {
        git: "push",
        instead: "publish",
        why: "publish names the branch once, leases the push and opens or updates the pull request",
        replace: |_| Replacement::steps(&[&["publish"]]),
    },
    Dropped {
        git: "pull",
        instead: "sync, then update",
        why: "sync fetches, lands what merged and restacks; update then brings the files",
        replace: |_| Replacement::steps(&[&["sync"], &["update"]]),
    },
    Dropped {
        git: "fetch",
        instead: "sync",
        why: "sync fetches and lands what merged",
        replace: |_| Replacement::steps(&[&["sync"]]),
    },
    Dropped {
        git: "add",
        instead: "save",
        why: "there is no index: every command and hook saves the copy",
        replace: |_| Replacement::steps(&[&["save"]]),
    },
    Dropped {
        git: "checkout",
        instead: "copy new",
        why: "each piece of work gets its own copy; there is nothing to switch",
        replace: |_| Replacement::steps(&[&["copy", "new"]]),
    },
    Dropped {
        git: "switch",
        instead: "copy new",
        why: "each piece of work gets its own copy; there is nothing to switch",
        replace: |_| Replacement::steps(&[&["copy", "new"]]),
    },
    Dropped {
        git: "worktree",
        instead: "copy new",
        why: "copies are loom-vcs's worktrees, made from a seed in about a second",
        replace: |_| Replacement::steps(&[&["copy", "new"]]),
    },
    Dropped {
        git: "stash",
        instead: "copy new",
        why: "work in progress is always saved in its change; start other work in another copy",
        replace: |_| Replacement::steps(&[&["copy", "new"]]),
    },
    Dropped {
        git: "branch",
        instead: "status",
        why: "a branch is named once, at publish; status lists each change's branch",
        replace: |_| Replacement::steps(&[&["status"]]),
    },
    Dropped {
        git: "rebase",
        instead: "move @ --onto <rev>, or sync",
        why: "sync restacks onto the base; move puts a change and those above it onto another",
        replace: |args| match revisions(args).first() {
            Some(onto) => Replacement::steps(&[&["move", "@", "--onto", onto]]),
            None => Replacement::steps(&[&["sync"]]),
        },
    },
    Dropped {
        git: "cherry-pick",
        instead: "new @, then restore --from <rev> --base <rev>-",
        why: "start a change, then apply the picked change's own diff to it",
        replace: |args| match revisions(args).first() {
            Some(rev) => {
                Replacement::steps(&[&["new", "@"], &["restore", "--from", rev, "--base", &format!("{rev}-")]])
            }
            None => Replacement::steps(&[&["help", "git"]]),
        },
    },
    Dropped {
        git: "merge",
        instead: "new @ <rev>...",
        why: "a merge is a new change with several parents",
        replace: |args| {
            let parents = revisions(args).into_iter().cloned();
            let next = Next::LoomVcs(["new".to_owned(), "@".to_owned()].into_iter().chain(parents).collect());
            Replacement { next: vec![next], ..Replacement::default() }
        },
    },
    Dropped {
        git: "reset",
        instead: "restore (--hard), undo (--soft, --mixed), or status (unstaging)",
        why: "restore takes files from another revision; undo reverts an operation",
        replace: reset,
    },
    Dropped {
        git: "commit --amend",
        instead: "describe",
        why: "saves already amend the change; describe changes its message",
        replace: |args| match message(args) {
            Some(message) => Replacement::steps(&[&["describe", "-m", message]]),
            None => Replacement::steps(&[&["describe"]]),
        },
    },
];

/// The refusal for a git command loom-vcs dropped, if `words` names one. `words` are the command line after the
/// global flags.
pub fn dropped(words: &[String]) -> Option<Failure> {
    let (first, args) = words.split_first()?;
    let entry = if first == "commit" && args.iter().take_while(|a| *a != "--").any(|a| a == "--amend") {
        DROPPED.iter().find(|d| d.git == "commit --amend")
    } else {
        DROPPED.iter().find(|d| d.git == first)
    }?;
    let replacement = (entry.replace)(args);
    let mut message = format!("loom-vcs has no `{}`: {}", entry.git, entry.why);
    if let Some(note) = replacement.note {
        message = format!("{message}; {note}");
    }
    let mut failure = Failure::new(Rule::DroppedCommand, message);
    failure.next = replacement.next;
    failure.options = replacement.options;
    Some(failure)
}

/// Every git command this map drops.
pub fn dropped_commands() -> impl Iterator<Item = &'static str> {
    DROPPED.iter().map(|d| d.git)
}

/// `reset` by what its flags ask for. `--hard` discards edits, which `restore` does; `--soft` and `--mixed` with a
/// revision take a commit back, which `undo` does; unstaging has nothing to do, as there is no index.
fn reset(args: &[String]) -> Replacement {
    let given = |flag: &str| args.iter().take_while(|a| *a != "--").any(|a| a == flag);
    let revisions = revisions(args);
    if given("--hard") && revisions.iter().all(|rev| *rev == "HEAD") {
        Replacement::steps(&[&["restore"]])
    } else if (given("--soft") || given("--mixed")) && !revisions.is_empty() {
        Replacement::steps(&[&["undo"]])
    } else if !given("--hard") && !given("--soft") && (revisions.is_empty() || args.iter().any(|a| a == "--")) {
        Replacement::steps(&[&["status"]])
            .noted("there is no index, so nothing is staged and the files stay as they are")
    } else {
        Replacement {
            options: vec![
                Alternative::new("take files from another revision", vec![Next::loom_vcs(&["restore"])]),
                Alternative::new("revert this session's last operation", vec![Next::loom_vcs(&["undo"])]),
            ],
            ..Replacement::default()
        }
    }
}

/// git's flags among these commands that take the next argument as their value.
const VALUE_FLAGS: &[&str] = &["-m", "--message", "-s", "--strategy", "-X", "--strategy-option"];

/// The arguments that are neither flags nor flag values: the revisions git would have taken.
fn revisions(args: &[String]) -> Vec<&String> {
    let mut revisions = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if VALUE_FLAGS.contains(&arg.as_str()) {
            args.next();
        } else if !arg.starts_with('-') {
            revisions.push(arg);
        }
    }
    revisions
}

fn message(args: &[String]) -> Option<&str> {
    args.iter().enumerate().find_map(|(i, arg)| match arg.as_str() {
        "-m" | "--message" => args.get(i + 1).map(String::as_str),
        _ => arg.strip_prefix("--message=").or_else(|| arg.strip_prefix("-m").filter(|m| !m.is_empty())),
    })
}

fn help_git(_: &Context, _: &ArgMatches) -> Result<Outcome, Failure> {
    let rows = DROPPED.iter().map(|d| json!({"git": d.git, "instead": d.instead, "why": d.why})).collect();
    let width = DROPPED.iter().map(|d| d.git.len()).max().unwrap_or(0);
    let human =
        DROPPED.iter().map(|d| format!("git {:width$}  loom-vcs {}\n    {}\n", d.git, d.instead, d.why)).collect();
    let mut data = serde_json::Map::new();
    data.insert("commands".to_owned(), Value::Array(rows));
    Ok(Outcome { data, human, ..Outcome::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn next(line: &str) -> Vec<Vec<String>> {
        dropped(&words(line)).expect(line).next.iter().map(Next::argv).collect()
    }

    #[test]
    fn the_map_drops_the_fourteen_git_commands_whose_model_loom_vcs_replaces() {
        assert_eq!(dropped_commands().count(), 14);
        for git in dropped_commands() {
            let failure = dropped(&words(git)).expect(git);
            assert_eq!(failure.rule, Rule::DroppedCommand);
            assert!(!failure.next.is_empty() || !failure.options.is_empty(), "{git} names its replacement");
        }
    }

    #[test]
    fn a_replacement_takes_the_revisions_and_message_git_was_given() {
        assert_eq!(next("rebase -i main"), [["loom-vcs", "move", "@", "--onto", "main"]]);
        assert_eq!(next("rebase"), [["loom-vcs", "sync"]]);
        assert_eq!(
            next("cherry-pick -x kztm"),
            [vec!["loom-vcs", "new", "@"], vec!["loom-vcs", "restore", "--from", "kztm", "--base", "kztm-"]]
        );
        assert_eq!(next("merge a b"), [["loom-vcs", "new", "@", "a", "b"]]);
        assert_eq!(next("merge -m both -s ours a"), [["loom-vcs", "new", "@", "a"]]);
        assert_eq!(next("commit --amend -m fix"), [["loom-vcs", "describe", "-m", "fix"]]);
        assert_eq!(next("commit --amend --message=fix"), [["loom-vcs", "describe", "-m", "fix"]]);
        assert_eq!(next("commit -mfix --amend"), [["loom-vcs", "describe", "-m", "fix"]]);
        assert_eq!(next("pull"), [["loom-vcs", "sync"], ["loom-vcs", "update"]]);
    }

    #[test]
    fn reset_maps_to_one_replacement_when_its_flags_settle_it_and_to_options_when_they_do_not() {
        assert_eq!(next("reset --hard"), [["loom-vcs", "restore"]]);
        assert_eq!(next("reset --hard HEAD"), [["loom-vcs", "restore"]]);
        assert_eq!(next("reset --soft HEAD~1"), [["loom-vcs", "undo"]]);
        assert_eq!(next("reset --mixed HEAD^"), [["loom-vcs", "undo"]]);
        assert_eq!(next("reset"), [["loom-vcs", "status"]]);
        assert_eq!(next("reset -- src/a.rs"), [["loom-vcs", "status"]]);
        let failure = dropped(&words("reset --hard abc123")).expect("dropped");
        assert!(failure.next.is_empty(), "alternatives are never steps");
        let labels: Vec<_> = failure.options.iter().map(|o| o.steps[0].argv()).collect();
        assert_eq!(labels, [["loom-vcs", "restore"], ["loom-vcs", "undo"]]);
    }

    #[test]
    fn commands_loom_vcs_has_are_not_dropped() {
        for line in ["commit -m done", "commit -- --amend", "new", "status", "move @ --onto trunk"] {
            assert!(dropped(&words(line)).is_none(), "{line}");
        }
    }
}
