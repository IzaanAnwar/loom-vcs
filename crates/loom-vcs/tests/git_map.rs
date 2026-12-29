//! The git map over generated lines, in process with the real command table: a dropped verb answers the same whatever
//! its arguments, its examples carry the caller's location flags and nothing else of the line, and a shared verb's
//! git-only flag names its help once the verb's command parses its own arguments.

mod common;

use std::path::Path;
use std::time::{Duration, SystemTime};

use clap::{Arg, ArgMatches};
use common::{NOW, check_envelope};
use loom_vcs::commands::{self, Command, Context, Outcome};
use loom_vcs::{Env, run};
use loom_vcs_core::locate::{Locate, Located};
use loom_vcs_core::rule::Failure;
use serde_json::Value;

/// Finds no copy anywhere, so a command that gets past parsing runs without one.
struct Nowhere;

impl Locate for Nowhere {
    fn locate(&self, _: &Path, _: Option<&str>) -> Result<Option<Located>, Failure> {
        Ok(None)
    }
}

fn reply(line: &[String]) -> (u8, Value) {
    reply_with(&commands::registry(), line)
}

fn reply_with(commands: &[&Command], line: &[String]) -> (u8, Value) {
    let env =
        Env { locate: Box::new(Nowhere), reports: None, now: || Ok(SystemTime::UNIX_EPOCH + Duration::from_secs(NOW)) };
    let argv: Vec<String> = std::iter::once("--json".to_owned()).chain(line.iter().cloned()).collect();
    let printed = run(commands, &argv, &env);
    (printed.code, check_envelope(&printed.stdout))
}

fn takes_a_message(command: clap::Command) -> clap::Command {
    command.arg(Arg::new("message").short('m'))
}

fn runs(_: &Context, _: &ArgMatches) -> Result<Outcome, Failure> {
    Ok(Outcome::default())
}

/// The real command table, with each shared verb's command built to take only `-m`, as a built command parses its
/// own arguments where a stub takes any.
fn with_shared_built(shared: &[String]) -> Vec<Command> {
    commands::registry()
        .into_iter()
        .filter(|command| shared.iter().any(|verb| command.path == [verb.as_str()]))
        .map(|command| Command {
            owner_only: command.owner_only,
            ..Command::new(command.path, "", takes_a_message, runs)
        })
        .collect()
}

fn words(line: &[&str]) -> Vec<String> {
    line.iter().map(|word| (*word).to_owned()).collect()
}

/// The map's verbs of one kind, as `help git` lists them.
fn verbs(kind: &str) -> Vec<String> {
    let (_, json) = reply(&words(&["help", "git"]));
    let rows = json["data"]["verbs"].as_array().expect("verbs").iter();
    rows.filter(|row| row["kind"] == kind).map(|row| row["verb"].as_str().expect("verb").to_owned()).collect()
}

/// Words a git line is made of: flags, paths, revisions, the separator and odd names.
const PIECES: &[&str] = &[
    "-f",
    "--force",
    "-a",
    "-b",
    "-d",
    "-D",
    "-n",
    "--dry-run",
    "--delete",
    "--tags",
    "--all",
    "-u",
    "--hard",
    "--soft",
    "-x",
    "-p",
    "-i",
    "--continue",
    "--abort",
    "-C",
    "-m",
    "--amend",
    "--no-verify",
    "-c",
    "--copy",
    "src/a.rs",
    "b c.rs",
    "-odd.rs",
    ".",
    "",
    "../x",
    "--",
    "HEAD",
    "HEAD~2",
    "@",
    "@-",
    "origin/main",
    "main",
    "a1b2c3d",
    "@{u}",
    "HEAD@{1}",
    "a..b",
    "trunk",
    "origin",
    "fix",
];

/// Argument lists from a fixed seed, so every run tests the same lines.
fn generated(count: usize) -> Vec<Vec<String>> {
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = move |bound: usize| {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).expect("fits") % bound
    };
    (0..count).map(|_| (0..next(6)).map(|_| PIECES[next(PIECES.len())].to_owned()).collect()).collect()
}

/// Location flags before the verb, as given, and as each example must carry them.
const LOCATIONS: &[(&[&str], &[&str])] = &[
    (&[], &[]),
    (&["-C", "../x"], &["-C", "../x"]),
    (&["--copy", "task"], &["--copy", "task"]),
    (&["-qC", "/a b", "--copy=t"], &["-C", "/a b", "--copy=t"]),
    (&["-C/r", "--at-op", "o"], &["-C/r"]),
];

/// `help git <verb>`'s intents, each `loom-vcs` example carrying these location flags after the program's name, and
/// each shell answer's effect naming the folder a `-C` among them gives.
fn intents_with(verb: &str, location: &[&str]) -> Value {
    let (_, json) = reply(&words(&["help", "git", verb]));
    let folder = location.iter().enumerate().find_map(|(at, word)| match word.strip_prefix("-C") {
        Some("") => location.get(at + 1).copied(),
        joined => joined,
    });
    let mut intents = json["data"]["intents"].clone();
    for intent in intents.as_array_mut().expect("intents") {
        if intent["kind"] == "shell" {
            if let Some(folder) = folder {
                intent["effect"] = format!("run it in {folder}: {}", intent["effect"].as_str().expect("effect")).into();
            }
        } else if let Some(example) = intent["example"].as_array_mut() {
            example.splice(1..1, location.iter().map(|flag| Value::from(*flag)));
        }
    }
    intents
}

#[test]
fn a_dropped_verb_answers_the_same_whatever_its_arguments_and_wherever_it_was_aimed() {
    let dropped = verbs("dropped");
    assert_eq!(dropped.len(), 24, "{dropped:?}");
    let lines = generated(16);
    for verb in &dropped {
        for (given, carried) in LOCATIONS {
            let intents = intents_with(verb, carried);
            assert!(!intents.as_array().expect("intents").is_empty(), "{verb}");
            for args in &lines {
                let line: Vec<String> = words(given).into_iter().chain([verb.clone()]).chain(args.clone()).collect();
                let (code, json) = reply(&line);
                assert_eq!((code, &json["error"]["rule"]), (2, &Value::from("dropped-command")), "{line:?}");
                assert_eq!(json["error"]["next"], serde_json::json!([["loom-vcs", "help", "git", verb]]), "{line:?}");
                assert_eq!(json["error"]["intents"], intents, "{line:?}");
            }
        }
    }
}

#[test]
fn a_git_only_flag_on_a_shared_verb_names_its_help_and_carries_its_intents() {
    let shared = verbs("shared");
    assert_eq!(shared, ["status", "diff", "log", "show", "commit", "restore", "revert", "clone", "gc"]);
    let built = with_shared_built(&shared);
    let others = commands::registry().into_iter().filter(|command| !built.iter().any(|b| b.path == command.path));
    let commands: Vec<&Command> = built.iter().chain(others).collect();
    let git_only: &[&[&str]] =
        &[&["-a"], &["--oneline"], &["--cached"], &["--staged"], &["-C", "HEAD"], &["HEAD"], &["--", "a.rs"]];
    for verb in &shared {
        for (given, carried) in LOCATIONS {
            let intents = intents_with(verb, carried);
            for args in git_only {
                let line: Vec<String> =
                    given.iter().chain([&verb.as_str()]).chain(args.iter()).map(|w| (*w).to_owned()).collect();
                let (code, json) = reply_with(&commands, &line);
                assert_eq!((code, &json["error"]["rule"]), (2, &Value::from("usage")), "{line:?}");
                assert_eq!(json["error"]["next"], serde_json::json!([["loom-vcs", "help", "git", verb]]), "{line:?}");
                assert_eq!(json["error"]["intents"], intents, "{line:?}");
            }
        }
    }
    let (code, json) = reply_with(&commands, &words(&["-C", "/elsewhere", "commit", "-m", "x"]));
    assert_eq!(code, 0, "location flags before the verb parse: {json}");
}
