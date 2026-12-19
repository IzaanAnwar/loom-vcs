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
        instead: "restore <paths> (-- <paths>, .), or copy new [<name>] [--at <rev>]",
        why: "each piece of work gets its own copy; there is nothing to switch, and restore discards edits to paths",
        replace: checkout,
    },
    Dropped {
        git: "switch",
        instead: "copy new [<name>] [--at <rev>]",
        why: "each piece of work gets its own copy; there is nothing to switch",
        replace: |args| copy_new(args, &["-c", "-C", "--create", "--force-create"]),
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
        instead: "status (listing), or copy new <name> [--at <rev>]",
        why: "a branch is named once, at publish; status lists each change's branch",
        replace: branch,
    },
    Dropped {
        git: "rebase",
        instead: "sync (onto trunk), or move @ --onto <rev>",
        why: "sync restacks onto the base; move puts a change and those above it onto another",
        replace: rebase,
    },
    Dropped {
        git: "cherry-pick",
        instead: "new @, then restore --from <rev> --base <rev>-",
        why: "start a change, then apply the picked change's own diff to it",
        replace: cherry_pick,
    },
    Dropped {
        git: "merge",
        instead: "sync, then update (trunk), or new @ <rev>...",
        why: "catching up with trunk is sync, which restacks without a merge commit; any other merge is a new change \
              with several parents",
        replace: merge,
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

/// A git revision in loom-vcs's names: trunk's names as `trunk`, `HEAD` and its ancestors as `@`, `@-`, `@--`, and
/// `origin/b` as `b@origin`. Hex ids, tags and plain names pass through. `None` when there is no plain equivalent,
/// so no replacement names a revision that would not resolve.
fn translate(rev: &str) -> Option<String> {
    let trunk = |name: &str| TRUNK_NAMES.contains(&name);
    if trunk(rev) || ["@{u}", "@{upstream}"].contains(&rev) {
        return Some("trunk".to_owned());
    }
    if let Some(back) = rev.strip_prefix("HEAD").or_else(|| (rev == "@").then_some("")) {
        let steps = match back {
            "" => 0,
            "~" => 1,
            carets if carets.chars().all(|c| c == '^') => carets.len(),
            tilde => tilde.strip_prefix('~')?.parse().ok()?,
        };
        return Some(format!("@{}", "-".repeat(steps)));
    }
    if let Some((remote, branch)) = rev.split_once('/').filter(|(remote, _)| REMOTES.contains(remote)) {
        return Some(if trunk(branch) || branch == "HEAD" { "trunk".to_owned() } else { format!("{branch}@{remote}") });
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./@".contains(c);
    (!rev.starts_with('-') && !rev.contains("..") && rev.chars().all(plain)).then(|| rev.to_owned())
}

/// Names git users give trunk.
const TRUNK_NAMES: &[&str] = &["main", "master", "trunk"];

/// Remote names whose `<remote>/<branch>` form is translated; any other `a/b` is a branch name with a slash.
const REMOTES: &[&str] = &["origin", "upstream"];

/// The revisions translated, or the replacement that explains the first one that cannot be.
fn translated(args: &[String]) -> Result<Vec<String>, Replacement> {
    revisions(args).into_iter().map(|rev| translate(rev).ok_or_else(|| untranslatable(rev))).collect()
}

fn untranslatable(arg: &str) -> Replacement {
    Replacement::steps(&[&["help", "git"]]).noted(format!("`{arg}` has no loom-vcs name; help git shows the map"))
}

/// `rebase` onto trunk is `sync`, which restacks onto the base. Onto anything else it is a `move`; `-i` reshapes a
/// stack, which has no single replacement.
fn rebase(args: &[String]) -> Replacement {
    if let Some(flag) = args.iter().find(|a| *a == "-i" || *a == "--interactive") {
        return untranslatable(flag);
    }
    let revisions = match translated(args) {
        Ok(revisions) => revisions,
        Err(replacement) => return replacement,
    };
    match revisions.first() {
        None => Replacement::steps(&[&["sync"]]),
        Some(onto) if onto == "trunk" => Replacement::steps(&[&["sync"]]),
        Some(onto) => Replacement::steps(&[&["move", "@", "--onto", onto]])
            .noted("move takes this change and those above it; name a stack's bottom change to move all of it"),
    }
}

fn cherry_pick(args: &[String]) -> Replacement {
    let revisions = match translated(args) {
        Ok(revisions) => revisions,
        Err(replacement) => return replacement,
    };
    match revisions.first() {
        None => Replacement::steps(&[&["help", "git"]]),
        Some(rev) => Replacement::steps(&[&["new", "@"], &["restore", "--from", rev, "--base", &format!("{rev}-")]]),
    }
}

/// `checkout` of paths discards their edits, which `restore` does; any other checkout starts other work.
fn checkout(args: &[String]) -> Replacement {
    if let Some(at) = args.iter().position(|a| a == "--") {
        let paths: Vec<&str> = args[at + 1..].iter().map(String::as_str).collect();
        return Replacement::steps(&[&[&["restore"][..], &paths].concat()]);
    }
    if args.iter().any(|a| a == ".") {
        return Replacement::steps(&[&["restore"]]);
    }
    copy_new(args, &["-b", "-B"])
}

/// A new copy, named by the flag in `create` that git would have named a branch with, at the revision given.
fn copy_new(args: &[String], create: &[&str]) -> Replacement {
    let name_at = args.iter().position(|a| create.contains(&a.as_str())).map(|i| i + 1);
    let rest: Vec<String> =
        args.iter().enumerate().filter(|(i, _)| Some(*i) != name_at).map(|(_, a)| a.clone()).collect();
    new_copy(name_at.and_then(|i| args.get(i)), &rest)
}

/// `copy new [name] [--at rev]`, with the first revision in `args` translated.
fn new_copy(name: Option<&String>, args: &[String]) -> Replacement {
    let at = match translated(args) {
        Ok(revisions) => revisions.into_iter().next(),
        Err(replacement) => return replacement,
    };
    let mut line = vec!["copy".to_owned(), "new".to_owned()];
    line.extend(name.cloned());
    line.extend(at.into_iter().flat_map(|at| ["--at".to_owned(), at]));
    Replacement { next: vec![Next::LoomVcs(line)], ..Replacement::default() }
}

/// `branch` lists, or starts work under a name. loom-vcs names a branch once, at publish, and never deletes or renames
/// one, so those forms list instead.
fn branch(args: &[String]) -> Replacement {
    const CHANGES: &[&str] = &["-d", "-D", "--delete", "-m", "-M", "--move", "-c", "-C", "--copy"];
    if args.iter().any(|a| CHANGES.contains(&a.as_str())) {
        return Replacement::steps(&[&["status"]])
            .noted("a published branch keeps its name and is never deleted; abandon drops a change, recoverably");
    }
    match args.split_first() {
        Some((name, start)) if !args.iter().any(|a| a.starts_with('-')) => new_copy(Some(name), start),
        _ => Replacement::steps(&[&["status"]]),
    }
}

/// `merge` of trunk, or of nothing, which git takes as the upstream, catches up: `sync` restacks onto the new trunk and
/// `update` brings the files, with no merge commit in the pull request.
fn merge(args: &[String]) -> Replacement {
    let revisions = match translated(args) {
        Ok(revisions) => revisions,
        Err(replacement) => return replacement,
    };
    if revisions.iter().all(|rev| rev == "trunk") {
        return Replacement::steps(&[&["sync"], &["update"]]);
    }
    let parents = revisions.into_iter();
    Replacement {
        next: vec![Next::LoomVcs(["new".to_owned(), "@".to_owned()].into_iter().chain(parents).collect())],
        ..Replacement::default()
    }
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
        assert_eq!(next("rebase feature@origin"), [["loom-vcs", "move", "@", "--onto", "feature@origin"]]);
        assert_eq!(next("rebase"), [["loom-vcs", "sync"]]);
        assert_eq!(
            next("cherry-pick -x kztm"),
            [vec!["loom-vcs", "new", "@"], vec!["loom-vcs", "restore", "--from", "kztm", "--base", "kztm-"]]
        );
        assert_eq!(next("merge a b"), [["loom-vcs", "new", "@", "a", "b"]]);
        assert_eq!(next("merge -m both -s ours origin/feature"), [["loom-vcs", "new", "@", "feature@origin"]]);
        for line in ["merge", "merge main", "merge origin/main", "merge --no-ff @{u}"] {
            assert_eq!(next(line), [["loom-vcs", "sync"], ["loom-vcs", "update"]], "{line}");
        }
        assert_eq!(next("commit --amend -m fix"), [["loom-vcs", "describe", "-m", "fix"]]);
        assert_eq!(next("commit --amend --message=fix"), [["loom-vcs", "describe", "-m", "fix"]]);
        assert_eq!(next("commit -mfix --amend"), [["loom-vcs", "describe", "-m", "fix"]]);
        assert_eq!(next("pull"), [["loom-vcs", "sync"], ["loom-vcs", "update"]]);
    }

    #[test]
    fn git_revision_names_become_loom_vcs_names_or_the_map() {
        for (git, loom) in [
            ("HEAD", "@"),
            ("HEAD~", "@-"),
            ("HEAD^^", "@--"),
            ("HEAD~3", "@---"),
            ("main", "trunk"),
            ("origin/main", "trunk"),
            ("origin/HEAD", "trunk"),
            ("@{u}", "trunk"),
            ("origin/feature", "feature@origin"),
            ("team/feature", "team/feature"),
            ("a1b2c3d", "a1b2c3d"),
            ("@-", "@-"),
        ] {
            assert_eq!(translate(git).as_deref(), Some(loom), "{git}");
        }
        for git in ["HEAD~x", "main~2", "a^", "a..b", "HEAD@{1}", ":/fix"] {
            assert_eq!(translate(git), None, "{git}");
        }
    }

    #[test]
    fn rebase_onto_trunk_is_sync_and_an_untranslatable_argument_names_help_git() {
        for line in ["rebase main", "rebase origin/main", "rebase @{u}"] {
            assert_eq!(next(line), [["loom-vcs", "sync"]], "{line}");
        }
        for line in ["rebase -i HEAD~3", "rebase main~2", "cherry-pick HEAD@{2}"] {
            assert_eq!(next(line), [["loom-vcs", "help", "git"]], "{line}");
            assert!(dropped(&words(line)).expect(line).message.contains("has no loom-vcs name"), "{line}");
        }
        assert_eq!(
            next("cherry-pick HEAD~2"),
            [vec!["loom-vcs", "new", "@"], vec!["loom-vcs", "restore", "--from", "@--", "--base", "@---"]]
        );
    }

    #[test]
    fn checkout_of_paths_is_restore_and_of_a_branch_is_a_new_copy() {
        assert_eq!(next("checkout -- src/a.rs b.rs"), [["loom-vcs", "restore", "src/a.rs", "b.rs"]]);
        assert_eq!(next("checkout ."), [["loom-vcs", "restore"]]);
        assert_eq!(next("checkout -b fix"), [["loom-vcs", "copy", "new", "fix"]]);
        assert_eq!(next("checkout -b fix origin/main"), [["loom-vcs", "copy", "new", "fix", "--at", "trunk"]]);
        assert_eq!(next("checkout origin/feature"), [["loom-vcs", "copy", "new", "--at", "feature@origin"]]);
        assert_eq!(next("switch -c fix"), [["loom-vcs", "copy", "new", "fix"]]);
        assert_eq!(next("switch main"), [["loom-vcs", "copy", "new", "--at", "trunk"]]);
        assert_eq!(next("switch"), [["loom-vcs", "copy", "new"]]);
    }

    #[test]
    fn branch_lists_with_status_and_a_new_name_starts_a_copy() {
        for line in ["branch", "branch -a", "branch --show-current", "branch -d old", "branch -m a b"] {
            assert_eq!(next(line), [["loom-vcs", "status"]], "{line}");
        }
        assert!(dropped(&words("branch -D old")).expect("dropped").message.contains("never deleted"));
        assert_eq!(next("branch fix"), [["loom-vcs", "copy", "new", "fix"]]);
        assert_eq!(next("branch fix origin/main"), [["loom-vcs", "copy", "new", "fix", "--at", "trunk"]]);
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
