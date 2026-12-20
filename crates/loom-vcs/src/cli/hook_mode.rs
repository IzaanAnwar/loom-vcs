//! What a hook answers when its command fails. A harness reads a hook's non-zero exit as "block the call" or "ignore
//! the hook", so every hook exits 0. `pre-tool` denies only a call that may land in a folder an update retired, with
//! the command that runs it from the copy. When it cannot decide (no store, a bad line, a bug) it gives no decision,
//! which leaves the call to the person's own permission rules: never an allow, and never a deny that one loom-vcs bug
//! would turn on every tool call on the machine. The other hooks warn.

use std::path::Path;

use loom_vcs_core::rule::{Failure, Warning, WarningKind};
use serde_json::json;

use super::output::Printed;
use crate::commands::Outcome;

/// The harness's decision denying a call from a retired folder. `copy` is the copy's live folder, when the folder
/// the call came from is still there to say which copy it was.
pub fn deny(copy: Option<&Path>) -> Printed {
    let reason = match copy {
        Some(copy) => format!(
            "this folder is an older folder of the copy, retired by an update; run the call from the copy: \
             cd '{}' && <the same command>",
            copy.display()
        ),
        None => "the current directory no longer exists, as after an update retired it; cd into the copy and run \
                 the call from there"
            .to_owned(),
    };
    let decision = json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
    }});
    Printed { stdout: format!("{decision}\n"), stderr: format!("loom-vcs: {reason}\n"), code: 0 }
}

/// `pre-tool` that could not decide: nothing on stdout, and why on stderr.
pub fn no_decision(failure: &Failure, report: Option<&Path>) -> Printed {
    let stderr = format!(
        "loom-vcs: hook pre-tool could not decide, so the call goes to your own permission rules: {}\n",
        explained(failure, report)
    );
    Printed { stdout: String::new(), stderr, code: 0 }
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
