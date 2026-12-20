//! What a command prints: with `--json`, one object on stdout and nothing else there; without it, text for a person,
//! with failures, warnings and next steps on stderr.

use std::path::PathBuf;

use loom_vcs_core::rule::{Alternative, Failure, Next, Warning};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::commands::Outcome;
use crate::commands::git_map::{self, Offered};
use crate::facts::Facts;

/// A command's result, ready to print.
pub struct Reply {
    pub result: Result<Outcome, Failure>,
    pub facts: Facts,
    /// The bug report, when the command hit a bug.
    pub report: Option<PathBuf>,
    /// What a git verb may mean, for a dropped verb or a shared one whose line did not parse.
    pub intents: Vec<Offered>,
}

/// What the process writes and the code it exits with.
#[derive(Debug, PartialEq, Eq)]
pub struct Printed {
    pub stdout: String,
    pub stderr: String,
    pub code: u8,
}

/// The envelope's version: bumped only when a field changes meaning or goes away.
const VERSION: u8 = 1;

#[derive(Serialize)]
struct Envelope<'a> {
    v: u8,
    ok: bool,
    op: Option<&'a str>,
    #[serde(flatten)]
    facts: &'a Facts,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<&'a Map<String, Value>>,
    warnings: Vec<WarningObject<'a>>,
    next: Vec<Vec<String>>,
    options: Vec<OptionObject<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<ErrorObject<'a>>,
}

#[derive(Serialize)]
struct OptionObject<'a> {
    label: &'a str,
    steps: Vec<Vec<String>>,
}

#[derive(Serialize)]
struct WarningObject<'a> {
    warning: &'static str,
    message: &'a str,
    next: Vec<Vec<String>>,
}

#[derive(Serialize)]
struct ErrorObject<'a> {
    code: u8,
    rule: &'static str,
    message: &'a str,
    retry: bool,
    retry_after_ms: Option<u64>,
    needs_owner: bool,
    next: Vec<Vec<String>>,
    options: Vec<OptionObject<'a>>,
    report: Option<String>,
    intents: &'a [Offered],
}

fn argvs(next: &[Next]) -> Vec<Vec<String>> {
    next.iter().map(Next::argv).collect()
}

fn option_objects(options: &[Alternative]) -> Vec<OptionObject<'_>> {
    options.iter().map(|option| OptionObject { label: &option.label, steps: argvs(&option.steps) }).collect()
}

impl Reply {
    pub fn code(&self) -> u8 {
        self.result.as_ref().err().map_or(0, |failure| failure.rule.exit_code())
    }

    pub fn print(&self, json: bool, quiet: bool) -> Printed {
        let (stdout, stderr) = if json { (self.json() + "\n", String::new()) } else { self.human(quiet) };
        Printed { stdout, stderr, code: self.code() }
    }

    pub fn json(&self) -> String {
        let (op, data, warnings, next, options) = match &self.result {
            Ok(outcome) => (
                outcome.op.as_deref(),
                Some(&outcome.data),
                outcome.warnings.as_slice(),
                argvs(&outcome.next),
                option_objects(&outcome.options),
            ),
            Err(_) => (None, None, &[][..], Vec::new(), Vec::new()),
        };
        let error = self.result.as_ref().err().map(|failure| ErrorObject {
            code: failure.rule.exit_code(),
            rule: failure.rule.name(),
            message: &failure.message,
            retry: failure.rule.retry(),
            retry_after_ms: failure.retry_after.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            needs_owner: failure.rule.needs_owner(),
            next: argvs(&failure.next),
            options: option_objects(&failure.options),
            report: self.report.as_deref().map(|path| path.display().to_string()),
            intents: &self.intents,
        });
        let envelope = Envelope {
            v: VERSION,
            ok: self.result.is_ok(),
            op,
            facts: &self.facts,
            data,
            warnings: warnings.iter().map(warning_object).collect(),
            next,
            options,
            error,
        };
        serde_json::to_string(&envelope).expect("the envelope is plain data")
    }

    fn human(&self, quiet: bool) -> (String, String) {
        match &self.result {
            Ok(outcome) => {
                let stdout = if quiet { String::new() } else { outcome.human.clone() };
                let mut stderr = String::new();
                for warning in &outcome.warnings {
                    stderr += &format!("warning: {} [{}]\n", warning.message, warning.kind.name());
                    stderr += &next_lines(&warning.next);
                }
                if !quiet {
                    stderr += &next_lines(&outcome.next);
                    stderr += &option_lines(&outcome.options);
                }
                (stdout, stderr)
            }
            Err(failure) => {
                let mut stderr = format!("loom-vcs: {} [{}]\n", failure.message, failure.rule.name());
                stderr += &git_map::lines(&self.intents);
                stderr += &next_lines(&failure.next);
                stderr += &option_lines(&failure.options);
                if let Some(report) = &self.report {
                    stderr += &format!("report: {}\n", report.display());
                }
                (String::new(), stderr)
            }
        }
    }
}

fn warning_object(warning: &Warning) -> WarningObject<'_> {
    WarningObject { warning: warning.kind.name(), message: &warning.message, next: argvs(&warning.next) }
}

fn next_lines(next: &[Next]) -> String {
    next.iter().map(|next| format!("next: {}\n", command_line(next))).collect()
}

fn command_line(next: &Next) -> String {
    next.argv().iter().map(|arg| quoted(arg)).collect::<Vec<_>>().join(" ")
}

/// One line per way forward: its label, then its steps joined as a shell would run them in order.
fn option_lines(options: &[Alternative]) -> String {
    options
        .iter()
        .map(|option| {
            let steps: Vec<String> = option.steps.iter().map(command_line).collect();
            format!("option {}: {}\n", option.label, steps.join(" && "))
        })
        .collect()
}

/// An argument as a POSIX shell reads it back: bare when it is plain, else single-quoted.
pub(crate) fn quoted(arg: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c);
    if !arg.is_empty() && arg.chars().all(plain) { arg.to_owned() } else { format!("'{}'", arg.replace('\'', "'\\''")) }
}
