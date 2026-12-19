//! The git commands loom-vcs does not have, and `help git`, which prints the map.
//!
//! A dropped command exits 2 `dropped-command`. An agent runs `next` as given, so it is filled from the arguments
//! only for the exact forms listed here; any other form, which could mean more than one thing, names
//! `help git <command>` and no guessed step.

use clap::{Arg, ArgMatches};
use loom_vcs_core::rule::{Failure, Next, Rule};
use serde_json::{Value, json};

use super::{Command, Context, Outcome};

pub const COMMANDS: &[Command] = &[Command::new(
    &["help", "git"],
    "Show what replaces each git command",
    |command| command.arg(Arg::new("command").value_name("COMMAND").help("Show only this git command's forms")),
    help_git,
)];

struct Dropped {
    git: &'static str,
    /// The replacement as a person reads it.
    instead: &'static str,
    why: &'static str,
    forms: &'static [Form],
}

/// One exact use of a git command and the steps that replace it.
struct Form {
    /// The arguments after the command, as words. A word may end in one slot: `<rev>`, `<ref>` (a revision not
    /// relative to the working change), `<trunk>`, `<name>`, `<msg>` or `<any>`, numbered when a form has two.
    /// `<paths>` and `<files>` take the rest of the line.
    git: &'static str,
    /// Each step a `loom-vcs` line, with the form's slots filled.
    steps: &'static [&'static str],
    note: Option<&'static str>,
}

const fn form(git: &'static str, steps: &'static [&'static str]) -> Form {
    Form { git, steps, note: None }
}

const fn noted(git: &'static str, steps: &'static [&'static str], note: &'static str) -> Form {
    Form { git, steps, note: Some(note) }
}

const PUBLISH: &[&str] = &["publish"];
const SYNC_UPDATE: &[&str] = &["sync", "update"];
const SYNC: &[&str] = &["sync"];
const SAVE: &[&str] = &["save"];
const COPY_NEW: &[&str] = &["copy new"];
const STATUS: &[&str] = &["status"];
const LEASED: &str = "publish leases every push, so it never overwrites work it has not seen";
const NOT_DELETED: &str = "a published branch keeps its name and is never deleted; abandon drops a change, recoverably";
const NOTHING_STAGED: &str = "there is no index, so nothing is staged and the files stay as they are";
const SAVED: &str = "saves already put every edit into the working change";

const DROPPED: &[Dropped] = &[
    Dropped {
        git: "push",
        instead: "publish",
        why: "publish names the branch once, leases the push and opens or updates the pull request",
        forms: &[
            form("", PUBLISH),
            form("origin", PUBLISH),
            form("origin HEAD", PUBLISH),
            form("-u origin HEAD", PUBLISH),
            form("--set-upstream origin HEAD", PUBLISH),
            form("--force-with-lease", PUBLISH),
            noted("-f", PUBLISH, LEASED),
            noted("--force", PUBLISH, LEASED),
        ],
    },
    Dropped {
        git: "pull",
        instead: "sync, then update",
        why: "sync fetches, lands what merged and restacks; update then brings the files",
        forms: &[
            form("", SYNC_UPDATE),
            form("--rebase", SYNC_UPDATE),
            form("--ff-only", SYNC_UPDATE),
            form("origin", SYNC_UPDATE),
            form("origin <trunk>", SYNC_UPDATE),
            form("--rebase origin <trunk>", SYNC_UPDATE),
        ],
    },
    Dropped {
        git: "fetch",
        instead: "sync",
        why: "sync fetches and lands what merged",
        forms: &[
            form("", SYNC),
            form("origin", SYNC),
            form("--all", SYNC),
            form("--prune", SYNC),
            form("origin <trunk>", SYNC),
        ],
    },
    Dropped {
        git: "add",
        instead: "save",
        why: "there is no index: every command and hook saves the copy",
        forms: &[
            form(".", SAVE),
            form("-A", SAVE),
            form("--all", SAVE),
            form("-u", SAVE),
            form("<files>", SAVE),
            form("-- <paths>", SAVE),
        ],
    },
    Dropped {
        git: "checkout",
        instead: "restore [--from <rev>] <paths>, or copy new [<name>] [--at <rev>]",
        why: "each piece of work gets its own copy, so there is nothing to switch; restore takes paths from a revision",
        forms: &[
            form("-- <paths>", &["restore <paths>"]),
            form(".", &["restore"]),
            form("<rev> -- <paths>", &["restore --from <rev> <paths>"]),
            form("-b <name>", &["copy new <name>"]),
            form("-b <name> <rev>", &["copy new <name> --at <rev>"]),
            form("<rev>", &["copy new --at <rev>"]),
        ],
    },
    Dropped {
        git: "switch",
        instead: "copy new [<name>] [--at <rev>]",
        why: "each piece of work gets its own copy; there is nothing to switch",
        forms: &[
            form("-c <name>", &["copy new <name>"]),
            form("--create <name>", &["copy new <name>"]),
            form("-c <name> <rev>", &["copy new <name> --at <rev>"]),
            form("<rev>", &["copy new --at <rev>"]),
        ],
    },
    Dropped {
        git: "worktree",
        instead: "copy new, copy list",
        why: "copies are loom-vcs's worktrees, made from a seed in about a second",
        forms: &[
            form("add <any>", COPY_NEW),
            form("add -b <name> <any>", &["copy new <name>"]),
            form("add <any> <rev>", &["copy new --at <rev>"]),
            form("add -b <name> <any> <rev>", &["copy new <name> --at <rev>"]),
            form("list", &["copy list"]),
        ],
    },
    Dropped {
        git: "stash",
        instead: "copy new",
        why: "work in progress is always saved in its change; start other work in another copy",
        forms: &[
            form("", COPY_NEW),
            form("push", COPY_NEW),
            form("-u", COPY_NEW),
            form("push -u", COPY_NEW),
            form("--include-untracked", COPY_NEW),
        ],
    },
    Dropped {
        git: "branch",
        instead: "status (listing), or copy new <name> [--at <rev>]",
        why: "a branch is named once, at publish; status lists each change's branch",
        forms: &[
            form("", STATUS),
            form("-a", STATUS),
            form("-r", STATUS),
            form("--list", STATUS),
            form("--show-current", STATUS),
            form("-v", STATUS),
            form("-vv", STATUS),
            form("<name>", &["copy new <name>"]),
            form("<name> <rev>", &["copy new <name> --at <rev>"]),
            noted("-d <any>", STATUS, NOT_DELETED),
            noted("-D <any>", STATUS, NOT_DELETED),
            noted("--delete <any>", STATUS, NOT_DELETED),
            noted("-m <any>", STATUS, NOT_DELETED),
            noted("-m <any> <any2>", STATUS, NOT_DELETED),
            noted("-M <any> <any2>", STATUS, NOT_DELETED),
        ],
    },
    Dropped {
        git: "rebase",
        instead: "sync (onto trunk), or move @ --onto <rev>",
        why: "sync restacks onto the base; move puts a change and those above it onto another",
        forms: &[
            form("", SYNC),
            form("<trunk>", SYNC),
            noted(
                "<ref>",
                &["move @ --onto <ref>"],
                "move takes this change and those above it; name a stack's bottom change to move all of it",
            ),
        ],
    },
    Dropped {
        git: "cherry-pick",
        instead: "new @, then restore --from <rev> --base <rev>-",
        why: "start a change, then apply the picked change's own diff to it",
        forms: &[
            form("<ref>", &["new @", "restore --from <ref> --base <ref>-"]),
            form("-x <ref>", &["new @", "restore --from <ref> --base <ref>-"]),
        ],
    },
    Dropped {
        git: "merge",
        instead: "sync, then update (trunk), or new @ <rev>...",
        why: "catching up with trunk is sync, which restacks without a merge commit; any other merge is a new change \
              with several parents",
        forms: &[
            form("", SYNC_UPDATE),
            form("<trunk>", SYNC_UPDATE),
            form("<ref>", &["new @ <ref>"]),
            form("<ref> <ref2>", &["new @ <ref> <ref2>"]),
        ],
    },
    Dropped {
        git: "reset",
        instead: "restore (--hard), or status (unstaging)",
        why: "restore discards the working change's edits; there is no index to unstage from",
        forms: &[
            form("--hard", &["restore"]),
            form("--hard HEAD", &["restore"]),
            noted("", STATUS, NOTHING_STAGED),
            noted("HEAD", STATUS, NOTHING_STAGED),
            noted("--mixed", STATUS, NOTHING_STAGED),
            noted("-q", STATUS, NOTHING_STAGED),
            noted("-- <paths>", STATUS, NOTHING_STAGED),
            noted("HEAD -- <paths>", STATUS, NOTHING_STAGED),
            noted("--mixed -- <paths>", STATUS, NOTHING_STAGED),
            noted("HEAD <files>", STATUS, NOTHING_STAGED),
        ],
    },
    Dropped {
        git: "commit --amend",
        instead: "describe",
        why: "saves already amend the working change; describe changes its message",
        forms: &[
            form("--amend", &["describe"]),
            noted("--amend --no-edit", SAVE, SAVED),
            form("--amend -m <msg>", &["describe -m <msg>"]),
            form("-m <msg> --amend", &["describe -m <msg>"]),
            form("--amend -m<msg>", &["describe -m <msg>"]),
            form("--amend --message=<msg>", &["describe -m <msg>"]),
        ],
    },
];

/// Names git users give trunk.
const TRUNK_NAMES: &[&str] = &["main", "master", "trunk"];

/// What a form's slots took from the line: each slot's name and its words.
type Captures = Vec<(&'static str, Vec<String>)>;

impl Form {
    fn matches(&self, args: &[String]) -> Option<Captures> {
        let mut captures = Captures::new();
        let mut at = 0;
        for word in self.git.split_whitespace() {
            let rest = &args[at..];
            if let Some(slot @ ("paths" | "files")) = word.strip_prefix('<').and_then(|w| w.strip_suffix('>')) {
                let paths_only = slot == "paths" || rest.iter().all(|arg| !arg.starts_with('-'));
                if rest.is_empty() || !paths_only {
                    return None;
                }
                captures.push((slot, rest.to_vec()));
                at = args.len();
                continue;
            }
            let arg = rest.first()?;
            at += 1;
            match word.split_once('<') {
                None if arg == word => {}
                None => return None,
                Some((literal, slot)) => {
                    let slot = slot.strip_suffix('>').expect("a slot ends in >");
                    captures.push((slot, vec![filled(slot, arg.strip_prefix(literal)?)?]));
                }
            }
        }
        (at == args.len()).then_some(captures)
    }

    fn steps(&self, captures: &Captures) -> Vec<Next> {
        let word = |word: &str| -> Vec<String> {
            let Some((before, rest)) = word.split_once('<') else { return vec![word.to_owned()] };
            let (slot, after) = rest.split_once('>').expect("a slot ends in >");
            let (_, values) = captures.iter().find(|(name, _)| *name == slot).expect("the form fills every slot");
            values.iter().map(|value| format!("{before}{value}{after}")).collect()
        };
        self.steps.iter().map(|step| Next::LoomVcs(step.split_whitespace().flat_map(word).collect())).collect()
    }
}

/// A slot's value from git's word, in loom-vcs's names; `None` when the word does not fit the slot.
fn filled(slot: &str, word: &str) -> Option<String> {
    let value = match slot.trim_end_matches(|c: char| c.is_ascii_digit()) {
        "rev" => return translate(word),
        "trunk" => return translate(word).filter(|rev| rev == "trunk"),
        "ref" => return translate(word).filter(|rev| !rev.starts_with('@')),
        "name" => is_name(word),
        "msg" => !word.is_empty(),
        "any" => !word.is_empty() && !word.starts_with('-'),
        _ => false,
    };
    value.then(|| word.to_owned())
}

/// A git revision in loom-vcs's names, for the only names whose meaning is certain: git's `HEAD` is the last commit,
/// the change below the working one, so `HEAD~n` is `@` with n+1 dashes; trunk's names are `trunk`; and `origin/b` is
/// `b@origin`. Anything else, a hash or a bare name included, may be a path or mean something else, so it is `None`.
fn translate(rev: &str) -> Option<String> {
    if TRUNK_NAMES.contains(&rev) {
        return Some("trunk".to_owned());
    }
    if let Some(back) = rev.strip_prefix("HEAD") {
        let below: u8 = match back {
            "" => 0,
            "~" | "^" => 1,
            tilde => tilde.strip_prefix('~')?.parse().ok()?,
        };
        return Some(format!("@{}", "-".repeat(usize::from(below) + 1)));
    }
    let branch = rev.strip_prefix("origin/")?;
    if TRUNK_NAMES.contains(&branch) {
        Some("trunk".to_owned())
    } else {
        is_name(branch).then(|| format!("{branch}@origin"))
    }
}

/// A name for a new copy or a branch: plain characters, no flag, no range.
fn is_name(word: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
    !word.is_empty() && !word.starts_with(['-', '/', '.']) && !word.contains("..") && word.chars().all(plain)
}

/// The map's row for a command line, if `words` names a dropped command.
fn entry(words: &[String]) -> Option<(&'static Dropped, &[String])> {
    let (first, args) = words.split_first()?;
    let git = if first == "commit" {
        args.iter().take_while(|a| *a != "--").any(|a| a == "--amend").then_some("commit --amend")?
    } else {
        first.as_str()
    };
    Some((DROPPED.iter().find(|d| d.git == git)?, args))
}

/// The refusal for a git command loom-vcs dropped, if `words` names one. `words` are the command line after the
/// global flags.
pub fn dropped(words: &[String]) -> Option<Failure> {
    let (entry, args) = entry(words)?;
    let command = &words[0];
    let mut message = format!("loom-vcs has no `git {}`: {}", entry.git, entry.why);
    let next = match entry.forms.iter().find_map(|form| form.matches(args).map(|captures| (form, captures))) {
        Some((form, captures)) => {
            if let Some(note) = form.note {
                message = format!("{message}; {note}");
            }
            form.steps(&captures)
        }
        None => {
            message =
                format!("{message}; this form has no exact replacement, and help git {command} lists those that do");
            vec![Next::loom_vcs(&["help", "git", command])]
        }
    };
    Some(Failure { next, ..Failure::new(Rule::DroppedCommand, message) })
}

/// Every git command this map drops.
pub fn dropped_commands() -> impl Iterator<Item = &'static str> {
    DROPPED.iter().map(|d| d.git)
}

impl Dropped {
    /// The git command's own word, as `commit` for `commit --amend`.
    fn command(&self) -> &'static str {
        self.git.split(' ').next().unwrap_or(self.git)
    }

    fn row(&self) -> Value {
        let forms: Vec<Value> = self
            .forms
            .iter()
            .map(|form| json!({"git": form.line(self.command()), "steps": form.steps, "note": form.note}))
            .collect();
        json!({"git": self.git, "instead": self.instead, "why": self.why, "forms": forms})
    }
}

impl Form {
    /// The form as git's whole line.
    fn line(&self, command: &str) -> String {
        format!("{command} {}", self.git).trim_end().to_owned()
    }
}

/// `help git` prints every dropped command; `help git <command>` prints that command's exact forms too.
fn help_git(_: &Context, args: &ArgMatches) -> Result<Outcome, Failure> {
    let asked = args.get_one::<String>("command");
    let rows: Vec<&Dropped> = DROPPED.iter().filter(|d| asked.is_none_or(|command| d.command() == command)).collect();
    if let (Some(command), []) = (asked, rows.as_slice()) {
        return Err(Failure::new(Rule::Usage, format!("`git {command}` is not in the map; loom-vcs may have it")));
    }
    let width = rows.iter().map(|d| d.git.len()).max().unwrap_or(0);
    let mut human = String::new();
    for d in &rows {
        human += &format!("git {:width$}  loom-vcs {}\n    {}\n", d.git, d.instead, d.why);
        for form in d.forms.iter().filter(|_| asked.is_some()) {
            human +=
                &format!("    git {}  =>  loom-vcs {}\n", form.line(d.command()), form.steps.join(", then loom-vcs "));
        }
    }
    let mut data = serde_json::Map::new();
    data.insert("commands".to_owned(), rows.iter().map(|d| d.row()).collect());
    Ok(Outcome { data, human, ..Outcome::default() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn next(line: &str) -> Vec<String> {
        let failure = dropped(&words(line)).expect(line);
        assert_eq!(failure.rule, Rule::DroppedCommand, "{line}");
        failure.next.iter().map(|step| step.argv()[1..].join(" ")).collect()
    }

    /// Each row of the map, by an example: git's line and the steps it gives.
    const ROWS: &[(&str, &[&str])] = &[
        ("push", &["publish"]),
        ("push origin", &["publish"]),
        ("push origin HEAD", &["publish"]),
        ("push -u origin HEAD", &["publish"]),
        ("push --set-upstream origin HEAD", &["publish"]),
        ("push --force-with-lease", &["publish"]),
        ("push -f", &["publish"]),
        ("push --force", &["publish"]),
        ("pull", &["sync", "update"]),
        ("pull --rebase", &["sync", "update"]),
        ("pull --ff-only", &["sync", "update"]),
        ("pull origin", &["sync", "update"]),
        ("pull origin main", &["sync", "update"]),
        ("pull --rebase origin master", &["sync", "update"]),
        ("fetch", &["sync"]),
        ("fetch origin", &["sync"]),
        ("fetch --all", &["sync"]),
        ("fetch --prune", &["sync"]),
        ("fetch origin main", &["sync"]),
        ("add .", &["save"]),
        ("add -A", &["save"]),
        ("add --all", &["save"]),
        ("add -u", &["save"]),
        ("add src/a.rs b.rs", &["save"]),
        ("add -- -odd.rs", &["save"]),
        ("checkout -- src/a.rs b.rs", &["restore src/a.rs b.rs"]),
        ("checkout .", &["restore"]),
        ("checkout main -- a.rs", &["restore --from trunk a.rs"]),
        ("checkout -b fix", &["copy new fix"]),
        ("checkout -b fix origin/main", &["copy new fix --at trunk"]),
        ("checkout origin/feature", &["copy new --at feature@origin"]),
        ("switch -c fix", &["copy new fix"]),
        ("switch --create fix", &["copy new fix"]),
        ("switch -c fix main", &["copy new fix --at trunk"]),
        ("switch main", &["copy new --at trunk"]),
        ("worktree add ../w", &["copy new"]),
        ("worktree add -b fix ../w", &["copy new fix"]),
        ("worktree add ../w origin/main", &["copy new --at trunk"]),
        ("worktree add -b fix ../w main", &["copy new fix --at trunk"]),
        ("worktree list", &["copy list"]),
        ("stash", &["copy new"]),
        ("stash push", &["copy new"]),
        ("stash -u", &["copy new"]),
        ("stash push -u", &["copy new"]),
        ("stash --include-untracked", &["copy new"]),
        ("branch", &["status"]),
        ("branch -a", &["status"]),
        ("branch -r", &["status"]),
        ("branch --list", &["status"]),
        ("branch --show-current", &["status"]),
        ("branch -v", &["status"]),
        ("branch -vv", &["status"]),
        ("branch fix", &["copy new fix"]),
        ("branch fix origin/main", &["copy new fix --at trunk"]),
        ("branch -d old", &["status"]),
        ("branch -D old", &["status"]),
        ("branch --delete old", &["status"]),
        ("branch -m new-name", &["status"]),
        ("branch -m old new", &["status"]),
        ("branch -M old new", &["status"]),
        ("rebase", &["sync"]),
        ("rebase origin/main", &["sync"]),
        ("rebase origin/feature", &["move @ --onto feature@origin"]),
        ("cherry-pick origin/feature", &["new @", "restore --from feature@origin --base feature@origin-"]),
        ("cherry-pick -x origin/feature", &["new @", "restore --from feature@origin --base feature@origin-"]),
        ("merge", &["sync", "update"]),
        ("merge origin/main", &["sync", "update"]),
        ("merge origin/feature", &["new @ feature@origin"]),
        ("merge origin/a origin/b", &["new @ a@origin b@origin"]),
        ("reset --hard", &["restore"]),
        ("reset --hard HEAD", &["restore"]),
        ("reset", &["status"]),
        ("reset HEAD", &["status"]),
        ("reset --mixed", &["status"]),
        ("reset -q", &["status"]),
        ("reset -- a.rs", &["status"]),
        ("reset HEAD -- a.rs", &["status"]),
        ("reset --mixed -- a.rs", &["status"]),
        ("reset HEAD a.rs b.rs", &["status"]),
        ("commit --amend", &["describe"]),
        ("commit --amend --no-edit", &["save"]),
        ("commit --amend -m fix", &["describe -m fix"]),
        ("commit -m fix --amend", &["describe -m fix"]),
        ("commit --amend -mfix", &["describe -m fix"]),
        ("commit --amend --message=fix", &["describe -m fix"]),
    ];

    #[test]
    fn each_row_of_the_map_gives_its_exact_steps_and_every_row_has_an_example() {
        for (line, steps) in ROWS {
            assert_eq!(next(line), *steps, "{line}");
        }
        let row_of = |line: &str| {
            let words = words(line);
            let (entry, args) = entry(&words).expect(line);
            entry.forms.iter().find(|form| form.matches(args).is_some()).map(|form| (entry.git, form.git))
        };
        let used: std::collections::BTreeSet<_> = ROWS.iter().map(|(line, _)| row_of(line)).collect();
        let all: std::collections::BTreeSet<_> =
            DROPPED.iter().flat_map(|d| d.forms.iter().map(move |f| (d.git, f.git))).map(Some).collect();
        assert_eq!(used, all, "every form has an example, and every example a form");
    }

    #[test]
    fn git_head_is_the_change_below_the_working_one() {
        for (git, loom) in [
            ("HEAD", "@-"),
            ("HEAD~", "@--"),
            ("HEAD^", "@--"),
            ("HEAD~1", "@--"),
            ("HEAD~3", "@----"),
            ("main", "trunk"),
            ("master", "trunk"),
            ("origin/main", "trunk"),
            ("origin/feature", "feature@origin"),
            ("origin/team/x", "team/x@origin"),
        ] {
            assert_eq!(translate(git).as_deref(), Some(loom), "{git}");
        }
        for git in
            ["feature", "a1b2c3d", "HEAD^^", "HEAD~x", "main~2", "a..b", "HEAD@{1}", "@{u}", "upstream/x", ":/fix"]
        {
            assert_eq!(translate(git), None, "{git}");
        }
        assert_eq!(next("checkout HEAD~1 -- a.rs"), ["restore --from @-- a.rs"]);
        assert_eq!(next("checkout HEAD -- a.rs"), ["restore --from @- a.rs"]);
    }

    #[test]
    fn a_form_outside_the_map_names_help_git_for_its_command_and_no_guessed_step() {
        for line in [
            "checkout src/a.rs",
            "checkout feature",
            "checkout a1b2c3d -- a.rs",
            "switch -",
            "rebase -i HEAD~3",
            "rebase HEAD~2",
            "rebase --continue",
            "rebase --abort",
            "merge --abort",
            "merge --continue",
            "cherry-pick a1b2c3d",
            "cherry-pick HEAD~2",
            "cherry-pick a..b",
            "reset --soft HEAD~1",
            "reset --hard origin/main",
            "reset a.rs",
            "reset HEAD@{1}",
            "push -u origin feature",
            "stash pop",
            "add -p",
            "commit --amend -a",
        ] {
            let failure = dropped(&words(line)).expect(line);
            let command = line.split(' ').next().expect("command");
            assert_eq!(failure.next, [Next::loom_vcs(&["help", "git", command])], "{line}");
            assert!(failure.options.is_empty(), "{line}");
            assert!(failure.message.contains("no exact replacement"), "{line}: {}", failure.message);
        }
    }

    #[test]
    fn notes_say_what_a_step_does_not() {
        let note = |line: &str| dropped(&words(line)).expect(line).message;
        assert!(note("reset HEAD a.rs").contains("nothing is staged"));
        assert!(note("branch -D old").contains("never deleted"));
        assert!(note("rebase origin/feature").contains("those above it"));
    }

    #[test]
    fn commands_loom_vcs_has_are_not_dropped() {
        for line in ["commit -m done", "commit -- --amend", "new", "status", "move @ --onto trunk"] {
            assert!(dropped(&words(line)).is_none(), "{line}");
        }
    }
}
