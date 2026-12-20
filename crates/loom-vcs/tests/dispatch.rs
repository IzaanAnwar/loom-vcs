//! The dispatcher in process, with commands made for the test: every rule's exit code against CONTRACT.md, bugs and
//! their reports, the retired-folder gate, and how warnings and next steps print.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use clap::{Arg, ArgMatches};
use common::{NOW, check_envelope};
use loom_vcs::commands::{self, Command, Context, Hook, Outcome, OwnerOnly};
use loom_vcs::{Env, Printed, run};
use loom_vcs_core::host::HostKind;
use loom_vcs_core::lanes::ids::{CopyId, GenId};
use loom_vcs_core::locate::{Locate, Located};
use loom_vcs_core::rule::{Alternative, Failure, Next, Rule, Warning, WarningKind};
use serde_json::Value;
use tempfile::TempDir;

fn fixed_now() -> Result<SystemTime, Failure> {
    Ok(SystemTime::UNIX_EPOCH + Duration::from_secs(NOW))
}

fn refuse(_: &Context, args: &ArgMatches) -> Result<Outcome, Failure> {
    let name = args.get_one::<String>("rule").expect("a rule");
    let rule = Rule::ALL.iter().copied().find(|rule| rule.name() == name).expect("a known rule");
    let mut failure = match rule {
        Rule::ApiLogin => HostKind::GitHub.login_needed("github.com"),
        rule => Failure::new(rule, "refused for the test"),
    };
    if rule == Rule::Busy {
        failure.retry_after = Some(Duration::from_millis(1500));
    }
    Err(failure)
}

fn panics(_: &Context, _: &ArgMatches) -> Result<Outcome, Failure> {
    panic!("the test's command broke")
}

fn reports_bug(_: &Context, _: &ArgMatches) -> Result<Outcome, Failure> {
    Err(Failure::new(Rule::Bug, "an invariant failed"))
}

fn refuses_a_write_to_the_past(_: &Context, _: &ArgMatches) -> Result<Outcome, Failure> {
    Err(Failure::new(Rule::Usage, "past states are read-only"))
}

fn warns(ctx: &Context, _: &ArgMatches) -> Result<Outcome, Failure> {
    let warning = Warning {
        kind: WarningKind::KeptHasSaves,
        message: "the change has later saves".into(),
        next: vec![Next::loom_vcs(&["abandon", "kztm"])],
    };
    Ok(Outcome {
        human: format!("ran in {}\n", ctx.dir.display()),
        warnings: vec![warning],
        next: vec![Next::loom_vcs(&["describe", "-m", "two words"])],
        options: vec![Alternative::new("keep the saves", vec![Next::loom_vcs(&["status"])])],
        ..Outcome::default()
    })
}

const COMMANDS: &[Command] = &[
    Command::new(&["refuse"], "", |c| c.arg(Arg::new("rule").required(true)), refuse),
    Command::new(&["panics"], "", |c| c, panics),
    Command::new(&["reports-bug"], "", |c| c, reports_bug),
    Command::new(&["warns"], "", |c| c, warns),
    Command { from_retired: true, ..Command::new(&["reads"], "", |c| c, warns) },
    Command::new(&["commit"], "", |c| c.arg(Arg::new("message").short('m').required(true)), warns),
    Command::new(&["diff"], "", |c| c, refuses_a_write_to_the_past),
    Command { from_retired: true, hook: Some(Hook::PreTool), ..Command::new(&["pre-tool-panics"], "", |c| c, panics) },
];

/// Locates every directory in one copy, as an older folder of it when `retired`; `--copy` reaches its live folder.
struct OneCopy {
    retired: bool,
}

impl Locate for OneCopy {
    fn locate(&self, _: &Path, copy: Option<&str>) -> Result<Option<Located>, Failure> {
        Ok(Some(Located {
            store: PathBuf::from("/store"),
            id: CopyId(7),
            copy: "task".into(),
            folder: PathBuf::from("/copies/task"),
            retired: (self.retired && copy.is_none()).then_some(GenId(3)),
        }))
    }
}

struct Run {
    printed: Printed,
    reports: TempDir,
}

fn run_with(locate: OneCopy, line: &[&str]) -> Run {
    let reports = TempDir::new().expect("scratch");
    let env = Env { locate: Box::new(locate), reports: Some(reports.path().to_owned()), now: fixed_now };
    let commands: Vec<&Command> = COMMANDS.iter().collect();
    let argv: Vec<String> = line.iter().map(|a| (*a).to_owned()).collect();
    Run { printed: run(&commands, &argv, &env), reports }
}

fn json(line: &[&str]) -> (u8, Value) {
    let ran = run_with(OneCopy { retired: false }, &[line, &["--json"]].concat());
    assert!(ran.printed.stderr.is_empty(), "{}", ran.printed.stderr);
    (ran.printed.code, check_envelope(&ran.printed.stdout))
}

/// CONTRACT.md's exit table: each code with the rules its row names in backticks.
fn contract_codes() -> Vec<(u8, String)> {
    let contract =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../CONTRACT.md")).expect("CONTRACT.md");
    let table = contract.split("## Exit codes").nth(1).expect("an exit code section");
    let mut codes = Vec::new();
    for row in table.lines().take_while(|line| !line.starts_with("## ")) {
        let cells: Vec<&str> = row.split('|').map(str::trim).collect();
        let Some(code) = cells.get(1).and_then(|cell| cell.parse::<u8>().ok()) else { continue };
        let rules = cells.get(3).copied().unwrap_or_default();
        let rules = rules.split(',').map(|rule| rule.trim().trim_matches('`')).filter(|rule| !rule.is_empty());
        codes.extend(rules.map(|rule| (code, rule.to_owned())));
    }
    codes
}

#[test]
fn every_rule_exits_with_the_code_contract_md_gives_it() {
    let contract = contract_codes();
    let names: Vec<&str> = contract.iter().map(|(_, rule)| rule.as_str()).collect();
    let all: Vec<&str> = Rule::ALL.iter().map(|rule| rule.name()).collect();
    assert_eq!(names, all, "CONTRACT.md lists every rule once, in the enum's order");
    for (code, name) in &contract {
        let (exit, json) = json(&["refuse", name]);
        let rule = Rule::ALL.iter().find(|rule| rule.name() == name).expect("listed");
        assert_eq!((exit, &json["error"]["code"]), (*code, &Value::from(*code)), "{name}");
        assert_eq!(json["error"]["rule"], name.as_str());
        assert_eq!(json["error"]["retry"], rule.retry(), "{name}");
        assert_eq!(json["error"]["needs_owner"], rule.needs_owner(), "{name}");
        assert_eq!(json["ok"], false);
    }
    assert_eq!(json(&["refuse", "busy"]).1["error"]["retry_after_ms"], 1500);
    assert_eq!(json(&["refuse", "api-login"]).1["error"]["next"], serde_json::json!([["gh", "auth", "setup-git"]]));
}

#[test]
fn a_panic_is_exit_1_with_a_report_named_by_the_clock_and_no_backtrace_for_the_person() {
    let ran = run_with(OneCopy { retired: false }, &["panics"]);
    assert_eq!(ran.printed.code, 1);
    assert!(ran.printed.stdout.is_empty());
    assert!(!ran.printed.stderr.contains("backtrace"), "{}", ran.printed.stderr);
    let reports: Vec<_> =
        std::fs::read_dir(ran.reports.path()).expect("reports").map(|e| e.expect("entry").path()).collect();
    assert_eq!(reports.len(), 1);
    let name = reports[0].file_name().expect("a name").to_string_lossy().into_owned();
    assert!(name.starts_with(&format!("{NOW}-")), "{name}");
    assert!(ran.printed.stderr.contains(&reports[0].display().to_string()), "{}", ran.printed.stderr);
    let report = std::fs::read_to_string(&reports[0]).expect("report");
    assert!(report.contains("the test's command broke") && report.contains("command: panics"), "{report}");

    let (code, json) = json(&["panics"]);
    assert_eq!((code, &json["error"]["rule"]), (1, &Value::from("bug")));
    assert!(Path::new(json["error"]["report"].as_str().expect("a report path")).is_absolute());
}

#[test]
fn a_command_that_reports_a_bug_gets_a_report_too() {
    let (code, json) = json(&["reports-bug"]);
    assert_eq!(code, 1);
    assert_eq!(json["error"]["message"], "an invariant failed");
    assert!(json["error"]["report"].is_string());
    let (_, json) = self::json(&["refuse", "usage"]);
    assert!(json["error"]["report"].is_null(), "only bugs write reports");
}

#[test]
fn from_a_retired_folder_only_commands_that_read_it_run_and_dash_c_there_is_still_there() {
    let retired = |line: &[&str]| {
        let ran = run_with(OneCopy { retired: true }, &[line, &["--json"]].concat());
        (ran.printed.code, check_envelope(&ran.printed.stdout))
    };
    for line in [&["warns"][..], &["-C", ".", "warns"], &["-C", "/copies/task.retired-3", "warns"]] {
        let (code, json) = retired(line);
        assert_eq!((code, &json["error"]["rule"]), (4, &Value::from("cwd-retired")), "{line:?}");
        assert_eq!(json["error"]["next"], serde_json::json!([["cd", "/copies/task"]]));
    }
    for line in [&["reads"][..], &["--copy", "task", "warns"]] {
        assert_eq!(retired(line).0, 0, "{line:?}");
    }
}

#[test]
fn warnings_and_next_steps_reach_both_a_script_and_a_person() {
    let (code, json) = json(&["warns"]);
    assert_eq!(code, 0);
    assert_eq!(json["copy"], "task");
    assert_eq!(json["warnings"][0]["warning"], "kept-has-saves");
    assert_eq!(json["warnings"][0]["next"], serde_json::json!([["loom-vcs", "abandon", "kztm"]]));
    assert_eq!(json["next"], serde_json::json!([["loom-vcs", "describe", "-m", "two words"]]));
    assert_eq!(json["options"], serde_json::json!([{"label": "keep the saves", "steps": [["loom-vcs", "status"]]}]));

    let ran = run_with(OneCopy { retired: false }, &["warns"]);
    assert!(ran.printed.stdout.starts_with("ran in "));
    assert!(ran.printed.stderr.contains("warning: the change has later saves [kept-has-saves]"));
    assert!(ran.printed.stderr.contains("next: loom-vcs describe -m 'two words'"), "{}", ran.printed.stderr);
    assert!(ran.printed.stderr.contains("option keep the saves: loom-vcs status"), "{}", ran.printed.stderr);
    let quiet = run_with(OneCopy { retired: false }, &["warns", "-q"]);
    assert!(quiet.printed.stdout.is_empty());
}

#[test]
fn a_usage_error_on_a_shared_git_verb_names_help_git_and_location_flags_go_before_the_verb() {
    for line in
        [&["commit", "-a", "-m", "x"][..], &["commit", "-C", "HEAD", "-m", "x"], &["commit", "--copy", "t", "-m", "x"]]
    {
        let (code, json) = json(line);
        assert_eq!((code, &json["error"]["rule"]), (2, &Value::from("usage")), "{line:?}");
        assert_eq!(json["error"]["next"], serde_json::json!([["loom-vcs", "help", "git", "commit"]]), "{line:?}");
    }
    let (_, after) = json(&["commit", "-C", "HEAD", "-m", "x"]);
    let message = after["error"]["message"].as_str().expect("a message");
    assert!(message.contains("unexpected argument '-C'"), "the parser refuses -C after the verb: {message}");
    let (code, other) = json(&["warns", "-C", "/elsewhere"]);
    assert_eq!((code, &other["error"]["next"]), (2, &serde_json::json!([])), "only a git verb names help git");
    let (code, parsed) = json(&["diff"]);
    assert_eq!((code, &parsed["error"]["next"]), (2, &serde_json::json!([])), "only a line that does not parse does");
    let ran = run_with(OneCopy { retired: false }, &["-C", "/elsewhere", "commit", "-m", "x"]);
    assert_eq!(ran.printed.code, 0, "{ran:?}", ran = ran.printed);
    assert!(ran.printed.stdout.contains("/elsewhere"), "{}", ran.printed.stdout);
}

#[test]
#[should_panic(expected = "nor a host's login setup")]
fn a_next_step_outside_the_closed_list_fails_the_suite() {
    common::check_next(&["gh".to_owned(), "auth".to_owned(), "login".to_owned()]);
}

#[test]
#[should_panic(expected = "dropped-command")]
fn a_next_step_naming_a_dropped_git_command_fails_the_suite() {
    common::check_next(&["loom-vcs", "-C", "x", "push", "--force"].map(str::to_owned));
}

#[test]
#[should_panic(expected = "not-owner")]
fn a_next_step_only_the_owner_can_take_fails_the_suite() {
    common::check_next(&["loom-vcs", "abandon", "kztm", "--force"].map(str::to_owned));
}

#[test]
#[should_panic(expected = "first slice")]
fn an_intent_example_outside_the_first_slice_fails_the_suite() {
    common::check_intent(&serde_json::json!({"command": "save", "example": ["loom-vcs", "save"]}));
}

#[test]
#[should_panic(expected = "not a command this build runs")]
fn an_intent_example_naming_a_dropped_git_verb_fails_the_suite() {
    common::check_intent(&serde_json::json!({"command": "publish", "example": ["loom-vcs", "push"]}));
}

#[test]
#[should_panic(expected = "not-owner")]
fn an_owner_only_example_not_marked_for_the_owner_fails_the_suite() {
    common::check_intent(&serde_json::json!({"command": "undo", "example": ["loom-vcs", "undo", "--any-actor"]}));
}

/// Finds no store: every command that needs one fails before it runs.
struct NoStore;

impl Locate for NoStore {
    fn locate(&self, _: &Path, _: Option<&str>) -> Result<Option<Located>, Failure> {
        Err(Failure::new(Rule::Usage, "no store here"))
    }
}

fn real(locate: Box<dyn Locate>, line: &[&str]) -> Printed {
    let env = Env { locate, reports: None, now: fixed_now };
    run(&commands::registry(), &line.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>(), &env)
}

type MakeLocate = fn() -> Box<dyn Locate>;

#[test]
fn a_hook_never_fails_the_tool_call_pre_tool_denies_only_a_retired_folder_and_the_rest_warn() {
    let hooks: Vec<_> = commands::registry().into_iter().filter(|command| command.hook.is_some()).collect();
    assert_eq!(hooks.len(), 5);
    let locates: [(&str, MakeLocate); 3] = [
        ("retired", || Box::new(OneCopy { retired: true })),
        ("live", || Box::new(OneCopy { retired: false })),
        ("no store", || Box::new(NoStore)),
    ];
    for command in hooks {
        for (place, locate) in locates {
            for extra in [&["--json"][..], &["--json", "--at-op"], &[]] {
                let line = [command.path, extra].concat();
                let printed = real(locate(), &line);
                assert_eq!(printed.code, 0, "{place} {line:?}: {printed:?}");
                let parsed = !extra.contains(&"--at-op");
                if command.hook == Some(Hook::PreTool) && place == "retired" && parsed {
                    let decision = common::check_decision(&printed.stdout);
                    let reason = decision["hookSpecificOutput"]["permissionDecisionReason"].as_str().expect("reason");
                    assert!(reason.contains("cd '/copies/task' && "), "{reason}");
                } else if command.hook == Some(Hook::PreTool) {
                    assert_eq!(
                        printed.stdout, "",
                        "no decision leaves the call to the person's own rules: {place} {line:?}"
                    );
                    assert!(printed.stderr.contains("could not decide"), "{place} {line:?}: {}", printed.stderr);
                } else if extra.contains(&"--json") {
                    let json = check_envelope(&printed.stdout);
                    assert_eq!(json["ok"], true, "{line:?}");
                    assert_eq!(json["warnings"][0]["warning"], "hook-failed", "{line:?}");
                } else {
                    assert!(printed.stderr.contains("[hook-failed]"), "{line:?}: {}", printed.stderr);
                }
            }
        }
    }
}

#[test]
fn a_pre_tool_hook_that_hits_a_bug_gives_no_decision_and_keeps_the_report() {
    for line in [&["pre-tool-panics"][..], &["pre-tool-panics", "--json"]] {
        let ran = run_with(OneCopy { retired: false }, line);
        assert_eq!((ran.printed.code, ran.printed.stdout.as_str()), (0, ""), "{line:?}");
        let reports = std::fs::read_dir(ran.reports.path()).expect("reports").count();
        assert_eq!(reports, 1, "{line:?}");
        assert!(ran.printed.stderr.contains("report: "), "{}", ran.printed.stderr);
    }
}

#[test]
fn from_a_retired_folder_exactly_status_save_and_the_hooks_run() {
    let mut ran = Vec::new();
    for command in commands::registry() {
        let printed = real(Box::new(OneCopy { retired: true }), &[command.path, &["--json"]].concat());
        if command.hook == Some(Hook::PreTool) {
            let decision = common::check_decision(&printed.stdout);
            assert_eq!(decision["hookSpecificOutput"]["permissionDecision"], "deny");
            ran.push(command.name());
            continue;
        }
        let json = check_envelope(&printed.stdout);
        match json["error"]["rule"].as_str() {
            Some("cwd-retired") => assert_eq!(json["error"]["next"], serde_json::json!([["cd", "/copies/task"]])),
            Some("not-owner") => assert_eq!(command.owner_only, OwnerOnly::Always, "{}", command.name()),
            _ => ran.push(command.name()),
        }
    }
    let hooks = ["hook session-start", "hook pre-tool", "hook post-tool", "hook session-end", "hook stop"];
    assert_eq!(ran, [&hooks[..], &["save", "status"]].concat());
}
