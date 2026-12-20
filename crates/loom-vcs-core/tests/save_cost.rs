//! What a save costs on the real store: flushes counted by where they go, asserted; times printed (run with
//! `--nocapture`), since they depend on the machine and its load. One content save on a 1,000-file tree, in this
//! process and as a process of its own as a hook runs it; one records-only write; and how long one sweep step holds
//! the store lock.

#![cfg(feature = "test-fault")]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Env, prov};
use loom_vcs_core::engine::{BackendKind, JjHistory, Repo, Rev};
use loom_vcs_core::lanes::history::{Edit, History as _, Published};

const FILES: usize = 1000;
const SAVES: usize = 30;

fn percentiles(mut times: Vec<Duration>) -> String {
    times.sort();
    let at = |p: f64| times[((times.len() - 1) as f64 * p).round() as usize].as_secs_f64() * 1000.0;
    format!("p50 {:.1} ms, p99 {:.1} ms over {}", at(0.5), at(0.99), times.len())
}

/// Where a flush went, by the part of the store it belongs to.
fn source(store: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(store).unwrap_or(path);
    let parts: Vec<&str> = rel.iter().map(|part| part.to_str().unwrap_or("?")).collect();
    match parts.as_slice() {
        ["HEAD" | "HEAD.tmp"] | [] => "head".into(),
        ["records", ..] => "records".into(),
        ["bridge", "objects", ..] => "objects".into(),
        ["bridge", "refs", ..] | ["bridge", "packed-refs"] => "refs".into(),
        ["repo", "op_store", kind, ..] => format!("op_store/{kind}"),
        ["repo", "index", ..] => "index".into(),
        ["repo", "store", ..] => "extras".into(),
        [first, ..] => (*first).into(),
    }
}

/// The flushes one child made, as (kind, source) to count.
fn flushes(store: &Path, action: &[&str]) -> BTreeMap<(String, String), usize> {
    let journal = store.with_extension("spike-journal");
    let _ = std::fs::remove_file(&journal);
    child(store, action, Some(&journal));
    let mut counted = BTreeMap::new();
    for line in std::fs::read_to_string(&journal).unwrap_or_default().lines() {
        let mut fields = line.split('\t');
        let (kind, path) = (fields.next().unwrap(), Path::new(fields.next().unwrap()));
        *counted.entry((kind.to_string(), source(store, path))).or_default() += 1;
    }
    counted
}

fn child(store: &Path, action: &[&str], journal: Option<&Path>) -> Duration {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"));
    command.args(["git", &store.display().to_string(), "-", "-"]).args(action);
    if let Some(journal) = journal {
        command.env("LOOM_VCS_FLUSH_LOG", journal);
    }
    let started = Instant::now();
    let out = command.output().unwrap();
    let took = started.elapsed();
    assert!(out.status.success() && out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    took
}

fn records_write(history: &mut JjHistory) {
    loop {
        let head = history.head().unwrap();
        let mut lanes = head.lanes;
        lanes.allocate();
        if let Published::Done(_) = history.publish(&head, Edit { lanes, carries: vec![], backups: vec![] }).unwrap() {
            return;
        }
    }
}

fn barriers(counted: &BTreeMap<(String, String), usize>) -> usize {
    counted.iter().filter(|((kind, _), _)| kind == "barrier").map(|(_, n)| n).sum()
}

#[test]
fn a_save_issues_one_barrier_and_its_costs_are_measured() {
    let env = Env::new(BackendKind::Git);
    let root = env.store.root().to_path_buf();
    let p = prov("spike");
    let files: Vec<(String, Vec<u8>)> =
        (0..FILES).map(|i| (format!("d{}/f{i}", i % 32), format!("file {i}\n").into_bytes())).collect();
    let edits: Vec<(&str, Option<&[u8]>)> = files.iter().map(|(f, b)| (f.as_str(), Some(b.as_slice()))).collect();
    let tip = env.store.write_change(&Rev::Commit(&env.store.root_commit_id()), &edits, "tree", &p).unwrap().commit_id;

    let content = flushes(&root, &["write", &tip, "d0/f0", "saved\n"]);
    let records = flushes(&root, &["records", "1"]);
    println!("flushes of one content save: {content:#?}");
    println!("flushes of one records-only write: {records:#?}");
    assert_eq!(barriers(&content), 1, "one barrier per content save");
    assert_eq!(barriers(&records), 1, "one barrier per records-only write");
    let elsewhere: Vec<_> = records.keys().filter(|(_, source)| source != "head" && source != "records").collect();
    assert!(elsewhere.is_empty(), "a records-only write flushes nothing of git's or jj's: {elsewhere:?}");

    let in_process: Vec<Duration> = (0..SAVES)
        .map(|i| {
            let text = format!("save {i}\n");
            let started = Instant::now();
            env.store.write_change(&Rev::Commit(&tip), &[("d1/f1", Some(text.as_bytes()))], "s", &p).unwrap();
            started.elapsed()
        })
        .collect();
    println!("one-file save on {FILES} files, in process: {}", percentiles(in_process));
    let as_process: Vec<Duration> =
        (0..SAVES).map(|i| child(&root, &["write", &tip, "d2/f2", &format!("hook {i}\n")], None)).collect();
    println!("one-file save on {FILES} files, as a process: {}", percentiles(as_process));

    let mut history = JjHistory::new(env.reopen(), Default::default());
    let records_only: Vec<Duration> = (0..SAVES)
        .map(|_| {
            let started = Instant::now();
            records_write(&mut history);
            started.elapsed()
        })
        .collect();
    println!("records-only write, in process: {}", percentiles(records_only));

    for _ in 0..3000 {
        records_write(&mut history);
    }
    let report = Repo::open(&root, &common::opts(1)).unwrap().sweep().unwrap();
    println!(
        "sweep of {} nodes in {} steps, {} left: the longest hold of the store lock, the last one's among them, {:.2} ms",
        report.removed,
        report.steps,
        report.left,
        report.longest_hold.as_secs_f64() * 1000.0
    );
    assert!(report.ran && report.steps > 1);
}
