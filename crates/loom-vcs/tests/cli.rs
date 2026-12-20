//! The command line's contract, end to end through the binary: one JSON object, the closed rules and their exit
//! codes, the git map, owner-only refusals, and no waiting on a terminal that is not there.

mod common;

use std::io::Write as _;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{Harness, schema_name};
use loom_vcs::commands::{self, git_map};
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
fn every_dropped_git_command_exits_2_and_names_its_replacement() {
    let h = Harness::default();
    for git in git_map::dropped_commands() {
        let words: Vec<&str> = git.split(' ').collect();
        let reply = h.json(h.home(), &words);
        assert_eq!((reply.code, reply.rule()), (2, "dropped-command"), "{git}");
        assert!(!reply.next().is_empty(), "{git} names a replacement");
        let (code, _, stderr) = h.human(h.home(), &words);
        assert_eq!(code, 2);
        assert!(stderr.contains("next: loom-vcs "), "{git}: {stderr}");
    }
}

#[test]
fn every_form_the_map_fills_from_arguments_gives_steps_that_parse() {
    let h = Harness::default();
    let samples = [
        "rebase origin/feature",
        "cherry-pick -x origin/feature",
        "merge origin/a origin/b",
        "commit --amend -m 'two words'",
        "checkout -- src/a.rs 'b c.rs'",
        "checkout HEAD~1 -- a.rs",
        "checkout -b fix origin/main",
        "switch -c fix main",
        "worktree add -b fix ../w main",
        "branch fix main",
        "branch -D old",
        "reset HEAD a.rs",
        "add -- -odd.rs",
        "rebase -i HEAD~3",
        "reset --soft HEAD~1",
        "checkout src/a.rs",
        "merge --abort",
    ];
    for sample in samples {
        let words = common::shell_words(sample);
        let line: Vec<&str> = words.iter().map(String::as_str).collect();
        assert_eq!(h.json(h.home(), &line).code, 2, "{sample}");
        h.human(h.home(), &line);
    }
    let reply = h.json(h.home(), &["merge", "--abort"]);
    assert_eq!(reply.next(), [["loom-vcs", "help", "git", "merge"]]);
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
fn help_git_prints_the_whole_map_and_one_command_with_its_exact_forms() {
    let h = Harness::default();
    let reply = h.json(h.home(), &["help", "git"]);
    assert_eq!(reply.code, 0);
    let rows = reply.json["data"]["commands"].as_array().expect("rows");
    let gits: Vec<&str> = rows.iter().map(|row| row["git"].as_str().expect("git")).collect();
    assert_eq!(gits, git_map::dropped_commands().collect::<Vec<_>>());

    let reply = h.json(h.home(), &["help", "git", "checkout"]);
    let rows = reply.json["data"]["commands"].as_array().expect("rows");
    assert_eq!(rows.len(), 1);
    let forms: Vec<&str> =
        rows[0]["forms"].as_array().expect("forms").iter().filter_map(|f| f["git"].as_str()).collect();
    assert!(forms.contains(&"checkout <rev> -- <paths>"), "{forms:?}");
    let (_, stdout, _) = h.human(h.home(), &["help", "git", "commit"]);
    assert!(
        stdout.contains("git commit --amend") && stdout.contains("describe") && stdout.contains("squash"),
        "{stdout}"
    );
    let (_, stdout, _) = h.human(h.home(), &["help", "git", "checkout"]);
    assert!(stdout.contains("git checkout <rev> -- <paths>  =>  loom-vcs restore --from <rev> <paths>"), "{stdout}");
    assert_eq!(h.json(h.home(), &["help", "git", "status"]).rule(), "usage");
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
        jsonschema::validator_for(&common::schema(name)).unwrap_or_else(|err| panic!("{name}: {err}"));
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
