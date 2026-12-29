//! The command line's contract, end to end through the binary: one JSON object, the closed rules and their exit
//! codes, the git map, owner-only refusals, and no waiting on a terminal that is not there.

mod common;

use std::io::Write as _;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{Harness, schema_name};
use loom_vcs::commands;
use loom_vcs::facts::changes::{Backup, BackupWhy, ChangeFacts, Conflict, ConflictKind};
use serde_json::Value;

#[test]
fn every_command_answers_with_one_json_object_that_matches_its_schemas() {
    let h = Harness::default();
    for command in commands::registry() {
        let reply = h.json(h.home(), command.path);
        assert_ne!(reply.code, 1, "{}: {:?}", command.name(), reply.json);
    }
    for line in
        [&["no-such-command"][..], &[], &["copy"], &["help", "git"], &["status", "--help"], &["push", "-C", "x"]]
    {
        h.json(h.home(), line);
    }
}

#[test]
fn json_is_answered_even_when_the_line_does_not_parse() {
    let h = Harness::default();
    let reply = h.json(h.home(), &["copy", "--no-such-flag"]);
    assert_eq!((reply.code, reply.rule()), (2, "usage"));
    assert!(reply.stderr.is_empty(), "nothing but the object is printed: {}", reply.stderr);
}

#[test]
fn a_dropped_git_line_names_only_help_git_whatever_its_arguments() {
    let h = Harness::default();
    for sample in ["push --dry-run", "pull origin feature", "checkout -b fix", "add -- -odd.rs", "rebase -i HEAD~3"] {
        let words = common::shell_words(sample);
        let line: Vec<&str> = words.iter().map(String::as_str).collect();
        let reply = h.json(h.home(), &line);
        assert_eq!(
            (reply.code, reply.next()),
            (2, vec![["loom-vcs", "help", "git", line[0]].map(str::to_owned).to_vec()]),
            "{sample}"
        );
        h.human(h.home(), &line);
    }
}

#[test]
fn a_git_verb_is_shared_when_registered_dropped_when_not_and_any_other_word_is_usage() {
    let h = Harness::default();
    for verb in ["rm", "tag", "init", "rev-parse", "ls-files", "remote", "config", "blame", "reflog", "clean"] {
        let reply = h.json(h.home(), &[verb, "-x"]);
        assert_eq!((reply.code, reply.rule()), (2, "dropped-command"), "{verb}");
    }
    for verb in ["status", "commit", "gc"] {
        assert_ne!(h.json(h.home(), &[verb]).rule(), "dropped-command", "{verb} runs as loom-vcs's own");
    }
    let reply = h.json(h.home(), &["pubish"]);
    assert_eq!(reply.rule(), "usage");
    let message = reply.json["error"]["message"].as_str().expect("a message");
    assert!(message.contains("'publish'") && message.contains("help git"), "{message}");
}

#[test]
fn a_dropped_verb_carries_what_it_may_mean_and_help_git_gives_the_same() {
    let h = Harness::default();
    let reply = h.json(h.home(), &["push", "--force"]);
    let intents = &reply.json["error"]["intents"];
    assert_eq!(intents[0]["command"], "publish", "{intents}");
    assert_eq!(intents[0]["example"], serde_json::json!(["loom-vcs", "publish"]));
    assert!(intents[0]["effect"].as_str().is_some_and(|effect| effect.contains("PR")), "{intents}");
    assert_eq!(&h.json(h.home(), &["help", "git", "push"]).json["data"]["intents"], intents);
}

#[test]
fn an_example_carries_the_callers_location_flags_given_before_the_verb() {
    let h = Harness::default();
    let reply = h.json(h.home(), &["-C", "../x", "--copy=task", "push", "-C", "y"]);
    let example = &reply.json["error"]["intents"][0]["example"];
    assert_eq!(example, &serde_json::json!(["loom-vcs", "-C", "../x", "--copy=task", "publish"]));
}

#[test]
fn a_command_not_built_yet_says_so_and_names_no_step() {
    let h = Harness::default();
    for line in [&["status"][..], &["commit", "-a"]] {
        let reply = h.json(h.home(), line);
        assert_eq!((reply.code, reply.rule(), reply.next()), (2, "not-built", vec![]), "{line:?}");
    }
}

#[test]
fn a_quoted_next_line_splits_as_a_shell_splits_it() {
    assert_eq!(common::shell_words("cd '/a b' x\\ y 'it'\\''s'"), ["cd", "/a b", "x y", "it's"]);
}

#[test]
fn version_and_help_answer_without_a_command() {
    let h = Harness::default();
    let version = h.json(h.home(), &["--version"]);
    assert_eq!((version.code, &version.json["data"]["version"]), (0, &Value::from(env!("CARGO_PKG_VERSION"))));
    for line in [&["help"][..], &["-q", "help"], &["help", "copy", "new"]] {
        let help = h.json(h.home(), line);
        assert_eq!(help.code, 0, "{line:?}");
        assert!(help.json["data"]["help"].as_str().is_some_and(|text| text.contains("Usage:")), "{line:?}");
    }
    let new = h.json(h.home(), &["help", "copy", "new"]);
    assert!(new.json["data"]["help"].as_str().is_some_and(|text| text.contains("copy new")));
}

#[test]
fn help_git_lists_every_git_verb_or_one() {
    let h = Harness::default();
    let reply = h.json(h.home(), &["help", "git"]);
    assert_eq!(reply.code, 0);
    let verbs = reply.json["data"]["verbs"].as_array().expect("verbs");
    for row in verbs {
        let verb = row["verb"].as_str().expect("verb");
        let expected = if common::named(&[verb]).is_some() { "shared" } else { "dropped" };
        assert_eq!(row["kind"], expected, "{verb}");
        assert_eq!(h.json(h.home(), &["help", "git", verb]).json["data"]["kind"], expected, "{verb}");
        h.human(h.home(), &["help", "git", verb]);
        if expected == "dropped" {
            let reply = h.json(h.home(), &[verb]);
            assert_eq!((reply.code, reply.rule()), (2, "dropped-command"), "{verb}");
            let (code, _, stderr) = h.human(h.home(), &[verb]);
            assert_eq!(code, 2);
            assert!(stderr.contains(&format!("next: loom-vcs help git {verb}")), "{verb}: {stderr}");
        }
    }
    assert_eq!(verbs.len(), 33);

    let reply = h.json(h.home(), &["help", "git", "status"]);
    assert_eq!((&reply.json["data"]["verb"], &reply.json["data"]["kind"]), (&"status".into(), &"shared".into()));
    let (_, stdout, _) = h.human(h.home(), &["help", "git"]);
    assert!(stdout.contains("no index") && stdout.contains("loom-vcs publish"), "{stdout}");
    let reply = h.json(h.home(), &["help", "git", "publish"]);
    assert_eq!((reply.rule(), reply.next()), ("usage", vec![["loom-vcs", "help", "git"].map(str::to_owned).to_vec()]));
}

#[test]
fn owner_only_commands_refuse_with_not_owner_and_no_flag_skips_the_check() {
    let h = Harness::default();
    for line in [&["gc"][..], &["abandon", "kztm", "--force"], &["undo", "--any-actor"], &["gc", "--yes"]] {
        let reply = h.json(h.home(), line);
        assert_eq!((reply.code, reply.rule()), (4, "not-owner"), "{line:?}");
        assert_eq!(reply.json["error"]["needs_owner"], true);
    }
    let reply = h.json(h.home(), &["abandon", "kztm"]);
    assert_ne!(reply.rule(), "not-owner", "plain abandon is not owner-only");
}

#[test]
fn no_command_waits_on_a_terminal_that_is_not_there() {
    let h = Harness::default();
    for command in commands::registry() {
        let mut child = h
            .command(h.home(), command.path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("starts");
        let mut stdin = child.stdin.take().expect("stdin");
        let held_open = if command.hook.is_some() {
            stdin.write_all(b"{}").expect("input");
            None
        } else {
            Some(stdin)
        };
        let started = Instant::now();
        while child.try_wait().expect("waits").is_none() {
            if started.elapsed() > Duration::from_secs(20) {
                child.kill().expect("killed");
                panic!("`{}` waited on stdin with no terminal", command.name());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(held_open);
    }
}

#[test]
fn every_command_has_a_schema_and_every_schema_a_command() {
    let mut expected: Vec<String> = commands::registry().iter().map(|c| schema_name(c)).collect();
    expected.extend(["envelope".to_owned(), "help-flag".to_owned(), "version-flag".to_owned()]);
    expected.sort();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("schemas");
    let mut found: Vec<String> = std::fs::read_dir(dir)
        .expect("schemas")
        .map(|entry| entry.expect("entry").file_name().into_string().expect("UTF-8"))
        .map(|name| name.strip_suffix(".json").unwrap_or_else(|| panic!("{name} is not a schema")).to_owned())
        .collect();
    found.sort();
    assert_eq!(found, expected);
    for name in &found {
        common::validator(name).unwrap_or_else(|err| panic!("{name}: {err}"));
    }
}

#[test]
fn a_test_build_takes_its_clock_from_the_environment() {
    let h = Harness::default();
    let output =
        h.command(h.home(), &["help", "git", "--json"]).env("LOOM_VCS_NOW", "yesterday").output().expect("runs");
    let json = common::check_envelope(&String::from_utf8(output.stdout).expect("UTF-8"));
    assert_eq!(output.status.code(), Some(2));
    assert!(json["error"]["message"].as_str().expect("a message").contains("LOOM_VCS_NOW"), "{json}");
}

#[cfg(unix)]
#[test]
fn a_current_directory_that_was_removed_is_answered_as_a_retired_one() {
    let h = Harness::default();
    let gone = h.home().join("pruned");
    std::fs::create_dir(&gone).expect("folder");
    let output = std::process::Command::new("sh")
        .args(["-c", r#"cd "$1" && rmdir "$1" && exec "$2" status --json"#, "sh"])
        .arg(&gone)
        .arg(env!("CARGO_BIN_EXE_loom-vcs"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH"))
        .env("HOME", h.home())
        .output()
        .expect("runs");
    let json = common::check_envelope(&String::from_utf8(output.stdout).expect("UTF-8"));
    assert_eq!(json["error"]["rule"], "cwd-retired", "{json}");
}

#[test]
fn the_fake_host_serves_on_loopback_only() {
    let h = Harness::default();
    assert!(h.hub().base_url().starts_with("http://127.0.0.1:"), "{}", h.hub().base_url());
}

#[test]
fn conflicts_and_backups_are_objects_the_envelope_schema_takes() {
    let facts = loom_vcs::facts::Facts {
        changes: ChangeFacts {
            conflicts: Some(vec![
                Conflict { change: "kztm".into(), path: Some("src/a.rs".into()), kind: ConflictKind::File },
                Conflict { change: "kztm".into(), path: None, kind: ConflictKind::Parent },
            ]),
            backups: Some(vec![Backup { id: "b1".into(), why: BackupWhy::ChangeGone }]),
            ..ChangeFacts::default()
        },
        ..loom_vcs::facts::Facts::default()
    };
    let mut json = serde_json::to_value(&facts).expect("serializes");
    let object = json.as_object_mut().expect("object");
    for (key, value) in [("v", 1.into()), ("ok", true.into()), ("op", Value::Null), ("data", serde_json::json!({}))] {
        object.insert(key.into(), value);
    }
    for key in ["warnings", "next", "options"] {
        object.insert(key.into(), serde_json::json!([]));
    }
    common::check_envelope(&format!("{json}\n"));
    assert_eq!(json["conflicts"][1], serde_json::json!({"change": "kztm", "path": null, "kind": "parent"}));
    assert_eq!(json["backups"][0], serde_json::json!({"id": "b1", "why": "change-gone"}));
}
