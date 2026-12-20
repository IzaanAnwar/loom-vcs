//! The git map: what loom-vcs answers for each git verb, and `help git`, which prints it.
//!
//! A git verb's kind comes from the registry. A verb loom-vcs registers too is shared, and runs as loom-vcs's own.
//! Any other is dropped: it exits 2 `dropped-command` with `next: help git <verb>`, a read-only step that is right
//! whatever the line meant, and the error lists what the verb may mean here, each with its command, an example and
//! what it does. No argument is read: a git line carries an intent and the state of a copy that no single step can
//! honour, so the map never guesses one, and the caller picks the meaning with its effect in front of it.

mod table;

use clap::{Arg, ArgMatches};
use loom_vcs_core::rule::{Failure, Next, Rule};
use serde::Serialize;
use serde_json::{Map, Value, json};

use self::table::{ABOUT, Example, GENERAL, GIT_VERBS, GitVerb, Intent};
use super::{Command, Context, Outcome};
use crate::cli::quoted;

pub const COMMANDS: &[Command] = &[Command::new(
    &["help", "git"],
    "Show what each git command may mean here, and what to run",
    |command| command.arg(Arg::new("verb").value_name("VERB").help("Show only this git verb")),
    help_git,
)];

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
    row(verb).map(|_| if registered(commands, verb) { Kind::Shared } else { Kind::Dropped })
}

fn row(verb: &str) -> Option<&'static GitVerb> {
    GIT_VERBS.iter().find(|row| row.verb == verb)
}

fn registered(commands: &[&Command], word: &str) -> bool {
    commands.iter().any(|command| command.path.first() == Some(&word))
}

/// One meaning as a reply offers it. `example` is a whole command line: a `loom-vcs` line, or a shell line when
/// `kind` is `shell`; `null` when no command does it yet, and `available` says when one comes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Offered {
    pub intent: &'static str,
    pub command: &'static str,
    pub example: Option<Vec<String>>,
    pub effect: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<&'static str>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub needs_owner: bool,
}

impl Intent {
    /// The intent offered to a caller who gave these location flags: a `loom-vcs` example runs where the caller's line
    /// would have, and a shell answer, which the caller runs by hand, names the folder `-C` gave.
    fn offered(&self, location: &[String]) -> Offered {
        let effect = match (&self.example, folder(location)) {
            (Example::Shell(_), Some(folder)) => format!("run it in {folder}: {}", self.effect),
            _ => self.effect.to_owned(),
        };
        let (example, available, kind) = match self.example {
            Example::LoomVcs(line) => {
                let head = std::iter::once("loom-vcs").chain(location.iter().map(String::as_str));
                (Some(head.chain(line.iter().copied()).map(str::to_owned).collect()), None, None)
            }
            Example::Shell(line) => (Some(line.iter().map(|word| (*word).to_owned()).collect()), None, Some("shell")),
            Example::Later(when) => (None, Some(when), None),
        };
        Offered {
            intent: self.intent,
            command: self.command,
            example,
            effect,
            available,
            kind,
            needs_owner: self.needs_owner,
        }
    }
}

/// The folder the last `-C` in the location flags names, as `-C dir` or `-Cdir`.
fn folder(location: &[String]) -> Option<&str> {
    let mut words = location.iter().map(String::as_str);
    let mut folder = None;
    while let Some(word) = words.next() {
        match word.strip_prefix("-C") {
            Some("") => folder = words.next(),
            Some(joined) => folder = Some(joined),
            None => {}
        }
    }
    folder
}

fn offered(intents: &[Intent], location: &[String]) -> Vec<Offered> {
    intents.iter().map(|intent| intent.offered(location)).collect()
}

/// A refusal of a git habit, with what the verb may mean here.
pub struct Refusal {
    pub failure: Failure,
    pub intents: Vec<Offered>,
}

/// The refusal for a dropped git verb, if `verb` is one. It is given the verb alone, never the line's arguments, and
/// `location`, the caller's `-C` and `--copy`, which every `loom-vcs` example carries as given.
pub fn dropped(commands: &[&Command], verb: &str, location: &[String]) -> Option<Refusal> {
    if kind(commands, verb)? != Kind::Dropped {
        return None;
    }
    let message = format!("loom-vcs has no `git {verb}`; pick what you meant from these");
    let failure = Failure::new(Rule::DroppedCommand, message).with_next(Next::loom_vcs(&["help", "git", verb]));
    Some(Refusal { failure, intents: offered(row(verb)?.intents, location) })
}

/// A line that did not parse, answered for a git habit. On a shared verb it may hold a flag or argument only git has,
/// or one git means otherwise, so it names `help git <verb>` and carries what the verb may mean, as a dropped verb
/// does; a command's own refusals once it parsed are its own. A first word that is neither a command nor a git verb may
/// be a git verb the map does not list, so the message names `help git` after clap's own suggestion.
pub fn unparsed(commands: &[&Command], words: &[String], location: &[String], failure: Failure) -> Refusal {
    let shared = |verb: &str| kind(commands, verb) == Some(Kind::Shared);
    match words.first().filter(|word| !word.starts_with('-')) {
        Some(verb) if shared(verb) => Refusal {
            failure: failure.with_next(Next::loom_vcs(&["help", "git", verb])),
            intents: row(verb).map(|row| offered(row.intents, location)).unwrap_or_default(),
        },
        Some(word) if !registered(commands, word) && kind(commands, word).is_none() => {
            let message = format!("{}; for a git command, see loom-vcs help git", failure.message);
            Refusal { failure: Failure { message, ..failure }, intents: Vec::new() }
        }
        _ => Refusal { failure, intents: Vec::new() },
    }
}

/// The meanings as a person reads them: each with its example, then what it does.
pub fn lines(intents: &[Offered]) -> String {
    intents
        .iter()
        .map(|offered| {
            let example = match (&offered.example, offered.available) {
                (Some(line), _) => line.iter().map(|word| shown(word)).collect::<Vec<_>>().join(" "),
                (None, Some(when)) => format!("{}, in {when}", offered.command),
                (None, None) => offered.command.to_owned(),
            };
            let shell = if offered.kind.is_some() { " (in the shell)" } else { "" };
            let owner = if offered.needs_owner { " (only the owner)" } else { "" };
            format!("  {}: {example}{shell}{owner}\n      {}\n", offered.intent, offered.effect)
        })
        .collect()
}

/// A word of an example as a shell reads it back. A word holding a `<placeholder>`, as `<rev>-`, is left bare for the
/// reader to fill.
fn shown(word: &str) -> String {
    let placeholder = word.find('<').is_some_and(|open| word[open..].contains('>'));
    if placeholder { word.to_owned() } else { quoted(word) }
}

/// `help git <verb>` lists what that verb may mean here; `help git` alone says how loom-vcs differs from git, what git
/// users most often mean, and which verbs the map knows.
fn help_git(_: &Context, args: &ArgMatches) -> Result<Outcome, Failure> {
    let commands = super::registry();
    let mut data = Map::new();
    let Some(verb) = args.get_one::<String>("verb") else {
        let verbs: Vec<&str> = GIT_VERBS.iter().map(|row| row.verb).collect();
        let kinds: Vec<Value> =
            verbs.iter().map(|verb| json!({"verb": verb, "kind": kind(&commands, verb).map(Kind::name)})).collect();
        let intents = offered(GENERAL, &[]);
        let human = format!(
            "{ABOUT}\n\nWhat git users most often mean:\n{}\nhelp git <verb> for one of: {}\n",
            lines(&intents),
            verbs.join(", ")
        );
        data.extend([
            ("verb".to_owned(), Value::Null),
            ("kind".to_owned(), Value::Null),
            ("intents".to_owned(), to_value(&intents)),
            ("verbs".to_owned(), Value::Array(kinds)),
        ]);
        return Ok(Outcome { data, human, ..Outcome::default() });
    };
    let Some(row) = row(verb) else {
        let failure = Failure::new(Rule::Usage, format!("`git {verb}` is not in the map"));
        return Err(failure.with_next(Next::loom_vcs(&["help", "git"])));
    };
    let kind = kind(&commands, verb).expect("a verb in the map");
    let lead = match kind {
        Kind::Shared => {
            format!("loom-vcs has `{verb}` too, and runs it as its own. What git's `{verb}` may mean here:")
        }
        Kind::Dropped => format!("loom-vcs has no `git {verb}`. What it may mean here:"),
    };
    let intents = offered(row.intents, &[]);
    let human = format!("{lead}\n{}", lines(&intents));
    data.extend([
        ("verb".to_owned(), Value::from(verb.as_str())),
        ("kind".to_owned(), Value::from(kind.name())),
        ("intents".to_owned(), to_value(&intents)),
    ]);
    Ok(Outcome { data, human, ..Outcome::default() })
}

fn to_value(intents: &[Offered]) -> Value {
    serde_json::to_value(intents).expect("intents are plain data")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{named, registry};

    #[test]
    fn a_git_verb_loom_vcs_registers_is_shared_and_every_other_is_dropped() {
        let commands = registry();
        let shared: Vec<&str> =
            GIT_VERBS.iter().map(|row| row.verb).filter(|verb| kind(&commands, verb) == Some(Kind::Shared)).collect();
        assert_eq!(shared, ["status", "diff", "log", "show", "commit", "restore", "revert", "clone", "gc"]);
        assert_eq!(kind(&commands, "publish"), None);
        assert_eq!(kind(&commands, "pubish"), None);
    }

    #[test]
    fn a_dropped_verb_names_its_help_and_its_rows_intents() {
        let commands = registry();
        for row in GIT_VERBS.iter().filter(|row| kind(&commands, row.verb) == Some(Kind::Dropped)) {
            let refusal = dropped(&commands, row.verb, &[]).expect(row.verb);
            assert_eq!(refusal.failure.next, [Next::loom_vcs(&["help", "git", row.verb])]);
            assert_eq!(refusal.intents, offered(row.intents, &[]), "{}", row.verb);
        }
    }

    #[test]
    fn commands_loom_vcs_has_are_not_dropped() {
        let commands = registry();
        for verb in ["commit", "new", "status", "move", "publish", "pubish"] {
            assert!(dropped(&commands, verb, &[]).is_none(), "{verb}");
        }
    }

    fn intents(verb: &str) -> &'static [Intent] {
        row(verb).expect(verb).intents
    }

    #[test]
    fn staging_offers_nothing_that_commits() {
        assert!(matches!(intents("add")[0].example, Example::LoomVcs(&["status"])));
        assert!(intents("add").iter().all(|intent| intent.command != "commit"));
    }

    #[test]
    fn push_never_offers_to_drop_a_change() {
        assert!(intents("push").iter().all(|intent| intent.command != "abandon"));
    }

    #[test]
    fn a_merge_says_its_files_come_with_update() {
        let merge = intents("merge").iter().find(|intent| intent.command == "new").expect("merge into this work");
        assert!(merge.effect.contains("run update"), "{}", merge.effect);
    }

    #[test]
    fn listing_files_reads_hidden_files_and_both_ignore_files_without_git() {
        let line = ["rg", "--files", "--hidden", "--no-require-git", "--ignore-file", ".loomignore"];
        assert!(matches!(intents("ls-files")[0].example, Example::Shell(shown) if shown == line));
    }

    #[test]
    fn effect_lines_claim_no_more_than_the_command_does() {
        let effect = |verb: &str, command: &str| {
            intents(verb).iter().find(|intent| intent.command == command).expect(command).effect
        };
        assert!(effect("commit", "commit").contains("new files included"));
        assert!(effect("pull", "sync").contains("onto its base"));
        assert!(effect("pull", "update").contains("cd back into"));
        assert!(!effect("reflog", "op log").contains("each one undoable"));
    }

    #[test]
    fn gc_offers_itself_for_the_owner_and_nothing_that_frees_no_space() {
        let gc = intents("gc");
        assert!(matches!(gc[0].example, Example::LoomVcs(&["gc"])) && gc[0].needs_owner);
        assert!(gc.iter().all(|intent| !intent.effect.contains("nothing is deleted")));
    }

    #[test]
    fn a_word_holding_a_placeholder_stays_bare_for_a_person() {
        let text = lines(&offered(intents("cherry-pick"), &[])) + &lines(&offered(intents("pull"), &[]));
        assert!(text.contains("--base <rev>-") && text.contains("--at <branch>@origin"), "{text}");
        assert!(lines(&offered(intents("pull"), &["-C".to_owned(), "a b".to_owned()])).contains("-C 'a b'"));
    }

    #[test]
    fn a_shell_answer_names_the_folder_the_caller_aimed_at() {
        let location = |line: &[&str]| line.iter().map(|word| (*word).to_owned()).collect::<Vec<_>>();
        for given in [location(&["-C", "../x"]), location(&["--copy", "t", "-C../x"])] {
            let rm = offered(intents("rm"), &given);
            assert!(rm[0].effect.starts_with("run it in ../x: "), "{}", rm[0].effect);
            assert!(lines(&rm).contains("in ../x"));
            assert!(!rm[1].effect.contains("../x"), "only a shell answer is run by hand");
        }
        let rm = offered(intents("rm"), &location(&["--copy", "t"]));
        assert_eq!(rm[0].effect, intents("rm")[0].effect, "--copy names no folder");
    }

    #[test]
    fn an_intent_names_its_own_command_and_every_verb_has_one() {
        let commands = registry();
        for row in GIT_VERBS {
            assert!(!row.intents.is_empty(), "{}", row.verb);
            for intent in row.intents {
                if let Example::LoomVcs(line) = intent.example {
                    let named = named(&commands, line).map(Command::name);
                    assert_eq!(named.as_deref(), Some(intent.command), "{}: {line:?}", row.verb);
                }
            }
        }
    }
}
