//! The end-to-end harness: the real binary in a scratch home, with a fixed clock and a fake host on loopback.
//!
//! Every run through it is checked as a caller would rely on it: with `--json`, stdout is exactly one object that
//! matches the envelope's schema and the command's own; every `next` the binary prints, in either mode, names a
//! command this build registers; and every example of a git verb's intents names a command of the first slice. A test
//! that runs the binary only through here cannot print a dead `next` or example.

#![allow(dead_code)]

use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use loom_vcs::commands::{self, Command as LoomCommand, Hook};
use loom_vcs_core::host::LoginSetup;
use loom_vcs_fakehub::FakeGitHub;
use serde_json::Value;
use tempfile::TempDir;

/// The time every run sees, in seconds since the epoch.
pub const NOW: u64 = 1_767_323_045;

pub struct Harness {
    home: TempDir,
    hub: OnceCell<FakeGitHub>,
}

/// One run: its exit code, the parsed object for a JSON run, and stderr.
#[derive(Debug)]
pub struct Reply {
    pub code: i32,
    pub json: Value,
    pub stderr: String,
}

impl Reply {
    pub fn rule(&self) -> &str {
        self.json["error"]["rule"].as_str().unwrap_or_default()
    }

    pub fn next(&self) -> Vec<Vec<String>> {
        serde_json::from_value(self.json["error"]["next"].clone()).expect("next is a list of argument vectors")
    }
}

impl Default for Harness {
    fn default() -> Self {
        Self { home: TempDir::new().expect("scratch home"), hub: OnceCell::new() }
    }
}

impl Harness {
    pub fn home(&self) -> &Path {
        self.home.path()
    }

    /// The fake host, started on first use, serving only on 127.0.0.1.
    pub fn hub(&self) -> &FakeGitHub {
        self.hub.get_or_init(FakeGitHub::start)
    }

    /// The binary with nothing from the caller's environment but `PATH`: home, config and state are the scratch home's.
    pub fn command(&self, dir: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_loom-vcs"));
        command.args(args).current_dir(dir).env_clear().env("HOME", self.home()).env("LOOM_VCS_NOW", NOW.to_string());
        for kept in ["PATH", "SystemRoot", "TMPDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(kept) {
                command.env(kept, value);
            }
        }
        if cfg!(windows) {
            command.env("USERPROFILE", self.home()).env("LOCALAPPDATA", self.home().join("local"));
        }
        command.env("XDG_STATE_HOME", self.home().join("state")).env("XDG_CONFIG_HOME", self.home().join("config"));
        command
    }

    /// Runs with `--json` and checks the reply.
    pub fn json(&self, dir: &Path, args: &[&str]) -> Reply {
        let output = self.command(dir, &[&["--json"], args].concat()).stdin(Stdio::null()).output().expect("runs");
        let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
        let stderr = String::from_utf8(output.stderr).expect("stderr is UTF-8");
        let json = match named(args).and_then(|command| command.hook) {
            Some(Hook::PreTool) => check_decision(&stdout),
            _ => check_json(args, &stdout),
        };
        Reply { code: output.status.code().expect("exited"), json, stderr }
    }

    /// Runs for a person and checks every `next:` line on stderr.
    pub fn human(&self, dir: &Path, args: &[&str]) -> (i32, String, String) {
        let output = self.command(dir, args).stdin(Stdio::null()).output().expect("runs");
        let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
        let stderr = String::from_utf8(output.stderr).expect("stderr is UTF-8");
        for line in stderr.lines() {
            let steps: Vec<&str> = match (line.strip_prefix("next: "), line.strip_prefix("option ")) {
                (Some(step), _) => vec![step],
                (_, Some(option)) => option.split_once(": ").expect("a label").1.split(" && ").collect(),
                _ => continue,
            };
            for step in steps {
                check_next(&shell_words(step));
            }
        }
        (output.status.code().expect("exited"), stdout, stderr)
    }
}

fn schemas() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("schemas")
}

pub fn schema(name: &str) -> Value {
    let path = schemas().join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

/// The schema file a command's data is checked against.
pub fn schema_name(command: &LoomCommand) -> String {
    command.path.join(".")
}

/// A schema's validator. A command's schema may name the envelope's definitions, as `help git` names its intent.
pub fn validator(name: &str) -> Result<jsonschema::Validator, String> {
    let envelope = jsonschema::Resource::from_contents(schema("envelope")).map_err(|err| err.to_string())?;
    jsonschema::options()
        .with_resource("json-schema:///envelope.json", envelope)
        .build(&schema(name))
        .map_err(|err| err.to_string())
}

fn validate(schema_name: &str, value: &Value, stdout: &str) {
    let validator = validator(schema_name).expect("a valid schema");
    let errors: Vec<String> =
        validator.iter_errors(value).map(|err| format!("{err} at {}", err.instance_path)).collect();
    assert!(errors.is_empty(), "{schema_name}.json rejects {stdout}: {errors:#?}");
}

/// Stdout of a JSON run: one object on one line, valid against the envelope, whose every `next` names a registered
/// command.
pub fn check_envelope(stdout: &str) -> Value {
    let line = stdout.strip_suffix('\n').unwrap_or_else(|| panic!("stdout ends in a newline: {stdout:?}"));
    assert!(!line.contains('\n'), "one line on stdout: {stdout}");
    let json: Value = serde_json::from_str(line).unwrap_or_else(|err| panic!("one JSON object ({err}): {stdout}"));
    validate("envelope", &json, stdout);
    let listed = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let warnings = listed(&json["warnings"]).into_iter().map(|w| w["next"].clone());
    let options =
        [listed(&json["options"]), listed(&json["error"]["options"])].into_iter().flatten().map(|o| o["steps"].clone());
    for next in [json["next"].clone(), json["error"]["next"].clone()].into_iter().chain(warnings).chain(options) {
        for argv in next.as_array().into_iter().flatten() {
            check_next(&serde_json::from_value::<Vec<String>>(argv.clone()).expect("an argument vector"));
        }
    }
    for intents in [&json["error"]["intents"], &json["data"]["intents"]] {
        intents.as_array().into_iter().flatten().for_each(check_intent);
    }
    json
}

/// The commands of the first slice, as the design lists them, and `gc`, which the first slice runs only through the
/// owner check: an intent's example names only these.
pub const SLICE_1: &[&str] = &[
    "clone",
    "status",
    "diff",
    "log",
    "show",
    "describe",
    "commit",
    "new",
    "update",
    "restore",
    "abandon",
    "move",
    "revert",
    "resolve",
    "backup list",
    "backup apply",
    "sync",
    "publish",
    "undo",
    "op log",
    "copy new",
    "copy list",
    "copy show",
    "copy close",
    "seed refresh",
    "hook session-start",
    "hook pre-tool",
    "hook post-tool",
    "hook session-end",
    "hook stop",
    "hook install",
    "shell-init",
    "help git",
    "gc",
];

/// An intent's `loom-vcs` example runs in this build as the intent's command, which is one of the first slice; one
/// marked for the owner is refused only for that. A shell example is shown, never run, so it is not checked.
pub fn check_intent(intent: &Value) {
    let command = intent["command"].as_str().expect("a command");
    let Some(example) = intent["example"].as_array().filter(|_| intent["kind"].is_null()) else { return };
    let argv: Vec<String> = example.iter().map(|word| word.as_str().expect("a word").to_owned()).collect();
    assert!(SLICE_1.contains(&command), "an example names a command of the first slice: {intent}");
    match loom_vcs::cli::runnable(&commands::registry(), &argv[1..]) {
        Ok(ran) => assert_eq!(ran.name(), command, "{intent}"),
        Err(why) if intent["needs_owner"] == true => assert!(why.starts_with("not-owner"), "{why}: {intent}"),
        Err(why) => panic!("an example is not a command this build runs ({why}): {intent}"),
    }
}

/// Stdout of `hook pre-tool`: the harness's decision, one object on one line, or nothing when it gives none, which
/// reads as `null`.
pub fn check_decision(stdout: &str) -> Value {
    if stdout.is_empty() {
        return Value::Null;
    }
    let line = stdout.strip_suffix('\n').unwrap_or_else(|| panic!("stdout ends in a newline: {stdout:?}"));
    let json: Value = serde_json::from_str(line).unwrap_or_else(|err| panic!("one JSON object ({err}): {stdout}"));
    validate("hook.pre-tool", &json, stdout);
    json
}

/// [`check_envelope`], and a successful run's data checked against its command's schema.
fn check_json(args: &[&str], stdout: &str) -> Value {
    let json = check_envelope(stdout);
    if json["ok"] == true {
        let data_schema = if args.iter().any(|a| *a == "--version" || *a == "-V") {
            "version-flag".to_owned()
        } else if args.iter().any(|a| *a == "--help" || *a == "-h") || (args.contains(&"help") && named(args).is_none())
        {
            "help-flag".to_owned()
        } else {
            schema_name(named(args).unwrap_or_else(|| panic!("a successful run names a command: {args:?}")))
        };
        validate(&data_schema, &json["data"], stdout);
    }
    json
}

/// A line as a POSIX shell splits it: words on spaces, with single quotes and backslash escapes, as the binary
/// quotes its `next` lines.
pub fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' => words.extend(word.take()),
            '\'' => {
                let quoted = word.get_or_insert_with(String::new);
                quoted.extend(chars.by_ref().take_while(|c| *c != '\''));
            }
            '\\' => word.get_or_insert_with(String::new).extend(chars.next()),
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    words
}

/// The registered command a line names.
pub fn named(line: &[&str]) -> Option<&'static LoomCommand> {
    commands::named(&commands::registry(), line)
}

/// A `next` is something a caller can run as given: `loom-vcs` with a registered command, `cd` into a folder, or
/// exactly a host tool's login setup.
pub fn check_next(argv: &[String]) {
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    match args.split_first() {
        Some((&"loom-vcs", _)) => {
            if let Err(why) = loom_vcs::cli::runnable(&commands::registry(), &argv[1..]) {
                panic!("next is not a command this build runs ({why}): {argv:?}");
            }
        }
        Some((&"cd", [dir])) => assert!(!dir.is_empty(), "cd names a folder: {argv:?}"),
        _ => assert!(
            LoginSetup::ALL.iter().any(|setup| setup.argv() == argv),
            "next is neither loom-vcs, cd, nor a host's login setup: {argv:?}"
        ),
    }
}
