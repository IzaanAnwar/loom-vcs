//! What a hook answers when it cannot run. A harness reads a hook's non-zero exit as "block the call" or "ignore the
//! hook", so a failed hook would either stop the agent for the wrong reason or switch the guard off. Instead every
//! hook exits 0: `pre-tool` denies the call with the reason and how to run it again, and the others warn.

use std::path::Path;

use loom_vcs_core::rule::{Failure, Next, Warning, WarningKind};
use serde_json::json;

use super::output::Printed;
use crate::commands::Outcome;

/// The harness's decision denying the tool call. Never an allow: that would approve the call past the person's own
/// permission rules.
pub fn deny(failure: &Failure, report: Option<&Path>) -> Printed {
    let mut reason = format!("loom-vcs could not check this call: {}", explained(failure, report));
    reason += &match failure.next.iter().find_map(|next| if let Next::Cd(dir) = next { Some(dir) } else { None }) {
        Some(dir) => format!(". Run it from the copy: cd '{}' && <the same command>", dir.display()),
        None => ". Run the same call again".to_owned(),
    };
    let decision = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
    }});
    Printed { stdout: format!("{decision}\n"), stderr: format!("loom-vcs: {reason}\n"), code: 0 }
}

/// A hook other than `pre-tool` that could not run: done, with the failure as a warning.
pub fn warned(failure: Failure, report: Option<&Path>) -> Outcome {
    let warning = Warning { kind: WarningKind::HookFailed, message: explained(&failure, report), next: failure.next };
    Outcome { warnings: vec![warning], options: failure.options, ..Outcome::default() }
}

fn explained(failure: &Failure, report: Option<&Path>) -> String {
    let mut text = format!("{} [{}]", failure.message, failure.rule.name());
    if let Some(report) = report {
        text += &format!("; report: {}", report.display());
    }
    text
}
