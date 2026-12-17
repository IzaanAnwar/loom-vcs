//! Spike S1 measurements: the git backend against the native store on a real repository.
//!
//!   engine_bench snapshots <git|native> <source-clone> <workdir> [snapshots] [writers]
//!     import the clone's HEAD, make a working copy, take N snapshots of one-file edits, then run W writer
//!     processes at once (N/W snapshots each, own working copy each), then crash recovery (needs `test-fault`).
//!   engine_bench history <git|native> <source-clone> <workdir>
//!     import the whole history of HEAD and export it again; every commit must come back with its own git id.
//!
//! The source clone is only read. Everything is written under <workdir>, which must not exist.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use loom_vcs_core::engine::{BackendKind, Identity, Provenance, Rev, Store, StoreOptions};

fn opts() -> StoreOptions {
    StoreOptions {
        identity: Identity { name: "Bench".into(), email: "bench@example.com".into() },
        fixed_time: None,
        id_seed: None,
    }
}

fn prov(who: &str) -> Provenance {
    [("loom.agent".to_string(), who.to_string()), ("loom.via".to_string(), "bench".to_string())].into()
}

fn kind(arg: &str) -> BackendKind {
    match arg {
        "git" => BackendKind::Git,
        "native" => BackendKind::Native,
        other => panic!("unknown backend {other}"),
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    ms(sorted[i])
}

fn tracked_text_files(wc: &Path, n: usize) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![wc.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let ft = e.file_type().unwrap();
            if ft.is_dir() {
                stack.push(e.path());
            } else if ft.is_file()
                && e.path().extension().is_some_and(|x| x == "md" || x == "ts" || x == "py" || x == "txt")
            {
                out.push(e.path());
                if out.len() == n {
                    return out;
                }
            }
        }
    }
    out
}

fn edit(file: &Path, i: usize) {
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new().append(true).open(file).unwrap();
    writeln!(f, "// bench edit {i}").unwrap();
}

fn print_stats(label: &str, store: &Store) {
    let s = store.stats().unwrap();
    println!(
        "| {label} | {} files | {:.1} MB | refs {} | loose objects {} | packs {} | op-store files {} | native objects {} |",
        s.files,
        s.bytes as f64 / 1e6,
        s.git_refs,
        s.git_loose_objects,
        s.git_pack_files,
        s.op_store_files,
        s.native_objects.map_or("-".to_string(), |n| n.to_string())
    );
}

fn snapshots(kind_arg: &str, source: &Path, work: &Path, n: usize, writers: usize) {
    let k = kind(kind_arg);
    std::fs::create_dir_all(work).unwrap();
    let store_dir = work.join("store");
    let t = Instant::now();
    let store = Store::init(&store_dir, k, &opts()).unwrap();
    let imported = store.import_git_ref(source, "HEAD", "trunk", &prov("bench")).unwrap();
    println!("| {kind_arg} | import HEAD | {:.0} ms | commit {} |", ms(t.elapsed()), &imported.commit_id[..12]);
    print_stats(&format!("{kind_arg} after import"), &store);

    let wc = work.join("wc-main");
    std::fs::create_dir_all(&wc).unwrap();
    let t = Instant::now();
    store.add_working_copy("main", &wc, Some(&Rev::Bookmark("trunk")), &prov("bench")).unwrap();
    println!("| {kind_arg} | working copy (full checkout) | {:.0} ms |", ms(t.elapsed()));
    let t = Instant::now();
    store.snapshot("main", &wc, &prov("bench")).unwrap();
    println!("| {kind_arg} | first snapshot (no edits, full stat walk) | {:.0} ms |", ms(t.elapsed()));

    let files = tracked_text_files(&wc, 20);
    let mut times = Vec::with_capacity(n);
    let all = Instant::now();
    for i in 0..n {
        edit(&files[i % files.len()], i);
        let t = Instant::now();
        let out = store.snapshot("main", &wc, &prov("bench")).unwrap();
        times.push(t.elapsed());
        assert!(out.op_id.is_some());
    }
    let total = all.elapsed();
    times.sort();
    println!(
        "| {kind_arg} | {n} snapshots of one-file edits | total {:.1} s | mean {:.1} ms | p50 {:.1} | p95 {:.1} | p99 {:.1} | max {:.1} |",
        total.as_secs_f64(),
        ms(total) / n as f64,
        percentile(&times, 0.5),
        percentile(&times, 0.95),
        percentile(&times, 0.99),
        ms(*times.last().unwrap())
    );
    print_stats(&format!("{kind_arg} after {n} snapshots"), &store);
    let t = Instant::now();
    let exported = store.export_git(&Rev::WorkingCopy("main"));
    println!(
        "| {kind_arg} | export final change to git | {:.0} ms | {:?} |",
        ms(t.elapsed()),
        exported.map(|s| s[..12].to_string())
    );

    // Concurrent writers: each process owns one working copy; all share the store.
    let per = n / writers;
    let mut wcs = vec![];
    for w in 0..writers {
        let name = format!("writer{w}");
        let dir = work.join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        store.add_working_copy(&name, &dir, Some(&Rev::Bookmark("trunk")), &prov("bench")).unwrap();
        wcs.push((name, dir));
    }
    let ops_before = store.oplog(usize::MAX).unwrap().len();
    let exe = std::env::current_exe().unwrap();
    let t = Instant::now();
    let children: Vec<_> = wcs
        .iter()
        .map(|(name, dir)| {
            Command::new(&exe)
                .args([
                    "writer",
                    kind_arg,
                    &store_dir.display().to_string(),
                    name,
                    &dir.display().to_string(),
                    &per.to_string(),
                ])
                .spawn()
                .unwrap()
        })
        .collect();
    for mut c in children {
        assert!(c.wait().unwrap().success(), "a writer failed");
    }
    let wall = t.elapsed();
    let reopened = Store::open(&store_dir, &opts()).unwrap();
    let heads_before_load = reopened.op_heads().unwrap().len();
    let ops_after = reopened.oplog(usize::MAX).unwrap().len();
    for (name, dir) in &wcs {
        let last = format!("writer edit {}", per - 1);
        let file = dir.join("WRITER.txt");
        assert!(std::fs::read_to_string(&file).unwrap().contains(&last));
        let saved = reopened.read_file(&Rev::WorkingCopy(name), "WRITER.txt").unwrap().unwrap();
        assert!(String::from_utf8_lossy(&saved).contains(&last), "{name} lost its last snapshot");
    }
    println!(
        "| {kind_arg} | {writers} writer processes x {per} snapshots | wall {:.1} s | {:.1} snapshots/s | ops added {} | op heads before load {} | all writes present |",
        wall.as_secs_f64(),
        (writers * per) as f64 / wall.as_secs_f64(),
        ops_after - ops_before,
        heads_before_load
    );
    print_stats(&format!("{kind_arg} after writers"), &reopened);

    crash_recovery(kind_arg, &store_dir, &wc);
}

fn writer(kind_arg: &str, store_dir: &Path, name: &str, dir: &Path, n: usize) {
    let _ = kind(kind_arg);
    let store = Store::open(store_dir, &opts()).unwrap();
    for i in 0..n {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("WRITER.txt")).unwrap();
        writeln!(f, "writer edit {i}").unwrap();
        drop(f);
        store.snapshot(name, dir, &prov(name)).unwrap();
    }
}

fn crash_recovery(kind_arg: &str, store_dir: &Path, wc: &Path) {
    if !cfg!(feature = "test-fault") {
        println!("| {kind_arg} | crash recovery | needs --features test-fault |");
        return;
    }
    let exe = std::env::current_exe().unwrap();
    for point in ["op_heads.remove_old.before", "tx.publish.before", "wc.finish.before"] {
        let status = Command::new(&exe)
            .args(["crash", kind_arg, &store_dir.display().to_string(), "main", &wc.display().to_string()])
            .env("LOOM_VCS_KILL_AT", point)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success(), "the child was not killed at {point}");
        let t = Instant::now();
        let store = Store::open(store_dir, &opts()).unwrap();
        let heads = store.op_heads().unwrap().len();
        let out = store.snapshot("main", wc, &prov("bench")).unwrap();
        let recovered = store.read_file(&Rev::WorkingCopy("main"), "CRASH.txt").unwrap();
        println!(
            "| {kind_arg} | crash at {point} | op heads after crash {heads} | reopen + recovering snapshot {:.0} ms | edit kept: {} | heads now {} |",
            ms(t.elapsed()),
            recovered.as_deref() == Some(b"crash edit\n".as_slice()),
            store.op_heads().unwrap().len(),
        );
        let _ = out;
        std::fs::remove_file(wc.join("CRASH.txt")).unwrap();
        store.snapshot("main", wc, &prov("bench")).unwrap();
    }
}

fn crash_child(kind_arg: &str, store_dir: &Path, name: &str, dir: &Path) {
    let _ = kind(kind_arg);
    let store = Store::open(store_dir, &opts()).unwrap();
    std::fs::write(dir.join("CRASH.txt"), "crash edit\n").unwrap();
    store.snapshot(name, dir, &prov("crash")).unwrap();
}

fn history(kind_arg: &str, source: &Path, work: &Path) {
    let k = kind(kind_arg);
    std::fs::create_dir_all(work).unwrap();
    let t = Instant::now();
    let store = Store::init(&work.join("store"), k, &opts()).unwrap();
    let imported = store.import_git_ref(source, "HEAD", "trunk", &prov("bench")).unwrap();
    let import = t.elapsed();
    let out = Command::new("git").arg("-C").arg(source).args(["rev-list", "HEAD"]).output().unwrap();
    let ids: Vec<String> = String::from_utf8(out.stdout).unwrap().lines().map(str::to_string).collect();
    print_stats(&format!("{kind_arg} history store"), &store);
    let target = work.join("export.git");
    Command::new("git").args(["init", "--quiet", "--bare"]).arg(&target).status().unwrap();
    let t = Instant::now();
    let tip = match k {
        BackendKind::Native => store.export_git_to(&Rev::Bookmark("trunk"), &target).unwrap(),
        BackendKind::Git => store.export_git(&Rev::Bookmark("trunk")).unwrap(),
    };
    let export = t.elapsed();
    let check_repo = if k == BackendKind::Native { target.clone() } else { store.git_dir() };
    let out = Command::new("git").arg("--git-dir").arg(&check_repo).args(["rev-list", &tip]).output().unwrap();
    let back: Vec<String> = String::from_utf8(out.stdout).unwrap().lines().map(str::to_string).collect();
    println!(
        "| {kind_arg} | history of {} commits | import {:.1} s | export {:.1} s | tip id equal: {} | every commit id equal: {} |",
        ids.len(),
        import.as_secs_f64(),
        export.as_secs_f64(),
        tip == imported.commit_id || k == BackendKind::Native && tip == ids[0],
        back == ids
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("snapshots") => snapshots(
            &args[2],
            Path::new(&args[3]),
            Path::new(&args[4]),
            args.get(5).map_or(1000, |n| n.parse().unwrap()),
            args.get(6).map_or(4, |n| n.parse().unwrap()),
        ),
        Some("history") => history(&args[2], Path::new(&args[3]), Path::new(&args[4])),
        Some("writer") => {
            writer(&args[2], Path::new(&args[3]), &args[4], Path::new(&args[5]), args[6].parse().unwrap())
        }
        Some("crash") => crash_child(&args[2], Path::new(&args[3]), &args[4], Path::new(&args[5])),
        _ => {
            eprintln!(
                "usage: engine_bench snapshots|history <git|native> <source-clone> <workdir> [snapshots] [writers]"
            );
            std::process::exit(2);
        }
    }
}
