//! What a save costs on the real store. Flushes are counted by where they go and asserted; times are printed (run
//! with `--nocapture`), since they depend on the machine and its load.
//!
//! Times the lane save against the working-copy snapshot it replaces, both measured in the same run on the
//! same store, over the three axes: files in the tree, history and refs (a deep trunk, branches into it, push
//! records), and as a process of its own, as a hook runs it. In this process the lane save is `Lanes::save` on the
//! real history with the reference copy backend, whose hinted capture reads only the named file, as the disk
//! backend's will, and whose journal is a file, as the disk backend's is. As a process it is what a hook does:
//! append to the journal and read it, open the store, read the change, write the tree, publish, clear the journal.

#![cfg(feature = "test-fault")]

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Env, prov};
use loom_vcs_core::engine::{BackendKind, JjHistory, Provenance, Repo, Rev};
use loom_vcs_core::lanes::dirty::{Dirty, Touched};
use loom_vcs_core::lanes::engine::{Lanes, Saved};
use loom_vcs_core::lanes::history::{Edit, History as _, Published};
use loom_vcs_core::lanes::ids::ChangeId;
use loom_vcs_core::lanes::journal::FileJournal;
use loom_vcs_core::lanes::memory::MemoryBackend;
use loom_vcs_fixtures::git;

const SAVES: usize = 30;
const BUDGET: Duration = Duration::from_secs(2);
/// No working copy: the child acts on the store alone.
const NO_COPY: (&str, &str) = ("-", "-");

/// The directory of the hook's journal, beside the store, named to the child as the copy's path.
fn journal_dir(store: &Path) -> std::path::PathBuf {
    let dir = store.with_extension("journal");
    if !dir.exists() {
        std::fs::create_dir_all(&dir).unwrap();
        FileJournal::make(&dir).unwrap();
    }
    dir
}

fn percentiles(mut times: Vec<Duration>) -> String {
    times.sort();
    let at = |p: f64| times[((times.len() - 1) as f64 * p).round() as usize].as_secs_f64() * 1000.0;
    format!("p50 {:.1} ms, p99 {:.1} ms over {}", at(0.5), at(0.99), times.len())
}

/// Where a flush went, by the part of the store it belongs to, or the hook's journal.
fn source(store: &Path, path: &Path) -> String {
    if path.starts_with(store.with_extension("journal")) {
        return "journal".into();
    }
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
fn flushes(store: &Path, copy: (&str, &str), action: &[&str]) -> BTreeMap<(String, String), usize> {
    let log = store.with_extension("flush-log");
    let _ = std::fs::remove_file(&log);
    child(store, copy, action, Some(&log));
    let mut counted = BTreeMap::new();
    for line in std::fs::read_to_string(&log).unwrap_or_default().lines() {
        let mut fields = line.split('\t');
        let (kind, path) = (fields.next().unwrap(), Path::new(fields.next().unwrap()));
        *counted.entry((kind.to_string(), source(store, path))).or_default() += 1;
    }
    counted
}

fn child(store: &Path, (copy, copy_path): (&str, &str), action: &[&str], log: Option<&Path>) -> Duration {
    let mut command = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"));
    command.args(["git", &store.display().to_string(), copy, copy_path]).args(action);
    if let Some(log) = log {
        command.env("LOOM_VCS_FLUSH_LOG", log);
    }
    let started = Instant::now();
    let out = command.output().unwrap();
    let took = started.elapsed();
    assert!(out.status.success() && out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    took
}

fn barriers(counted: &BTreeMap<(String, String), usize>) -> usize {
    counted.iter().filter(|((kind, _), _)| kind == "barrier").map(|(_, n)| n).sum()
}

/// The journal's flushes: none where the system names its boot, as macOS and Linux do; Windows names none, so there
/// each journal write is flushed.
fn assert_journal_flushes(counted: &BTreeMap<(String, String), usize>) {
    let journal: usize = counted.iter().filter(|((_, source), _)| source == "journal").map(|(_, n)| n).sum();
    if cfg!(any(target_vendor = "apple", target_os = "linux")) {
        assert_eq!(journal, 0, "the journal flushes nothing where the boot is named: {counted:#?}");
    }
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

/// A change as lane code names it, from jj's letter form.
fn change_id(letters: &str) -> ChangeId {
    let jj = jj_lib::backend::ChangeId::try_from_reverse_hex(letters).unwrap();
    ChangeId::new(jj_lib::object_id::ObjectId::as_bytes(&jj)).unwrap()
}

/// A file of a tree of `files`, spread over directories of about 32.
fn path(i: usize, files: usize) -> String {
    format!("d{}/f{i}", i % (files / 32).max(1))
}

/// One store to time saves on.
struct Shape {
    name: &'static str,
    files: usize,
    /// Commits on trunk: the first holds every file, each later one changes one.
    trunk: usize,
    /// Someone else's branches, spread over trunk.
    branches: usize,
    /// Branches this store pushed, each with its push record.
    pushes: usize,
}

const SHAPES: [Shape; 3] = [
    Shape { name: "1k files", files: 1_000, trunk: 1, branches: 0, pushes: 0 },
    Shape { name: "10k files", files: 10_000, trunk: 1, branches: 0, pushes: 0 },
    Shape {
        name: "1k files, trunk 5k deep, 100 branches, 20 pushes",
        files: 1_000,
        trunk: 5_000,
        branches: 100,
        pushes: 20,
    },
];

/// A bare remote holding the shape's trunk as `main` and its branches, written by `git fast-import`.
fn remote(dir: &Path, shape: &Shape) -> git::Repo {
    let remote = git::Repo::init_bare(&dir.join("remote.git"));
    let mut stream = String::new();
    for n in 1..=shape.trunk {
        let time = 1_700_000_000 + n;
        stream += &format!("commit refs/heads/main\nmark :{n}\ncommitter T <t@example.com> {time} +0000\ndata 0\n");
        let changed = if n == 1 { 0..shape.files } else { n % shape.files..n % shape.files + 1 };
        for i in changed {
            let text = format!("file {i} at {n}\n");
            stream += &format!("M 100644 inline {}\ndata {}\n{text}", path(i, shape.files), text.len());
        }
    }
    for b in 0..shape.branches {
        stream += &format!("reset refs/heads/b{b}\nfrom :{}\n\n", 1 + b * shape.trunk / shape.branches);
    }
    remote.git_stdin(&["fast-import", "--quiet"], stream.as_bytes());
    remote
}

/// The shape's store: trunk and branches fetched, its pushes made and fetched back, and one change on trunk to save
/// into. Returns trunk's head and the change's letters.
fn build(env: &Env, shape: &Shape, p: &Provenance) -> (String, String) {
    let remote = remote(env.dir.path(), shape);
    let url = remote.path.display().to_string();
    env.store.authorize_local_remote(&remote.path).unwrap();
    env.store.fetch("origin", &url, p).unwrap();
    let trunk = remote.out(&["rev-parse", "main"]);
    for i in 0..shape.pushes {
        let file = format!("mine/{i}");
        let mine = env.store.write_change(&Rev::Commit(&trunk), &[(&file, Some(b"mine\n"))], "mine", p).unwrap();
        env.store.push("origin", &url, &format!("mine-{i}"), &Rev::Commit(&mine.commit_id), &[], p).unwrap();
    }
    env.store.fetch("origin", &url, p).unwrap();
    let change = env.store.write_change(&Rev::Commit(&trunk), &[("saved.txt", Some(b"0\n"))], "saved", p).unwrap();
    (trunk, change.change_id)
}

/// `Lanes::save` of one hinted file, timed without the write itself.
fn lane_saves(env: &Env, change: &str, p: &Provenance) -> Vec<Duration> {
    let mut history = JjHistory::new(env.reopen(), p.clone());
    let mut backend = MemoryBackend::over(history.trees_mut()).unwrap();
    backend.journals_in(&env.dir.path().join("lane-journals"));
    let outside = backend.outside();
    let mut lanes = Lanes::new(&mut history, &mut backend);
    let (copy, _) = lanes.create("bench", &change_id(change)).unwrap();
    (0..SAVES)
        .map(|i| {
            let lane = lanes.lane(copy).unwrap();
            outside.write_at_name(&lane.place, "saved.txt", Some(format!("save {i}\n").as_bytes())).unwrap();
            let touched = Touched { generation: lane.live.unwrap().id, path: "saved.txt".into() };
            let dirty = Dirty::Paths([touched].into());
            let started = Instant::now();
            let saved = lanes.save(copy, &dirty, BUDGET).unwrap();
            let took = started.elapsed();
            assert!(matches!(&saved, Saved::Done(report) if report.in_history), "{saved:?}");
            took
        })
        .collect()
}

/// The snapshot of a working copy on trunk with one file written, timed without the write itself.
fn snapshots(env: &Env, trunk: &str, p: &Provenance) -> Vec<Duration> {
    let copy = env.wc_path("wc");
    env.store.add_working_copy("wc", &copy, Some(&Rev::Commit(trunk)), p).unwrap();
    (0..SAVES)
        .map(|i| {
            std::fs::write(copy.join("saved.txt"), format!("snapshot {i}\n")).unwrap();
            let started = Instant::now();
            env.store.snapshot("wc", &copy, p).unwrap();
            started.elapsed()
        })
        .collect()
}

#[test]
fn a_save_issues_one_barrier_and_a_sweep_step_holds_the_store_lock_briefly() {
    let env = Env::new(BackendKind::Git);
    let root = env.store.root().to_path_buf();
    let (_, change) = build(&env, &SHAPES[0], &prov("spike"));

    let journal = journal_dir(&root).display().to_string();
    let content = flushes(&root, ("-", &journal), &["hook-save", &change, "saved.txt", "saved\n"]);
    let records = flushes(&root, NO_COPY, &["records", "1"]);
    println!("flushes of one hook's save: {content:#?}");
    println!("flushes of one records-only write: {records:#?}");
    assert_eq!(barriers(&content), 1, "one barrier per content save");
    assert_journal_flushes(&content);
    assert_eq!(barriers(&records), 1, "one barrier per records-only write");
    let elsewhere: Vec<_> = records.keys().filter(|(_, source)| source != "head" && source != "records").collect();
    assert!(elsewhere.is_empty(), "a records-only write flushes nothing of git's or jj's: {elsewhere:?}");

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

#[test]
fn a_lane_save_is_timed_against_the_snapshot_over_files_history_and_refs_and_as_a_process() {
    for shape in &SHAPES {
        let env = Env::new(BackendKind::Git);
        let root = env.store.root().to_path_buf();
        let p = prov("bench");
        let building = Instant::now();
        let (trunk, change) = build(&env, shape, &p);
        println!("{}: built in {:.1} s", shape.name, building.elapsed().as_secs_f64());

        let journal = journal_dir(&root).display().to_string();
        let content = flushes(&root, ("-", &journal), &["hook-save", &change, "saved.txt", "counted\n"]);
        assert_eq!(barriers(&content), 1, "{}: one barrier per save: {content:#?}", shape.name);
        assert_journal_flushes(&content);

        let lane = lane_saves(&env, &change, &p);
        let snapshot = snapshots(&env, &trunk, &p);
        let copy = env.wc_path("wc").display().to_string();
        let hook: Vec<Duration> = (0..SAVES)
            .map(|i| child(&root, ("-", &journal), &["hook-save", &change, "saved.txt", &format!("hook {i}\n")], None))
            .collect();
        let snapshot_hook: Vec<Duration> = (0..SAVES)
            .map(|i| child(&root, ("wc", &copy), &["write-snapshot", "saved.txt", &format!("hook {i}\n")], None))
            .collect();
        println!("{}: lane save in process   {}", shape.name, percentiles(lane));
        println!("{}: snapshot in process    {}", shape.name, percentiles(snapshot));
        println!("{}: lane save as a process {}", shape.name, percentiles(hook));
        println!("{}: snapshot as a process  {}", shape.name, percentiles(snapshot_hook));
    }
}
