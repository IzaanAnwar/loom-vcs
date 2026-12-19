//! Spike S1 measurements: the git backend against the native store on a real repository.
//!
//!   engine_bench snapshots <git|native> <source-clone> <workdir> [snapshots] [writers]
//!     import the clone's HEAD, make a working copy, take N snapshots of one-file edits, then run W writer
//!     processes at once (N/W snapshots each, own working copy each), then crash recovery (needs `test-fault`).
//!   engine_bench history <git|native> <source-clone> <workdir>
//!     import the whole history of HEAD and export it again; every commit must come back with its own git id.
//!
//!   engine_bench writeload <git|native> <source-clone> <workdir> <actors> <per-actor> [keep-refs]
//!     threshold 1: A actor processes snapshot at once (own working copy each, P snapshots each); the git backend
//!     first gets K extra keep refs in packed-refs, runs `git pack-refs --all` every 10 s during the load, and
//!     fetches from a local bare remote with and without negotiation tips. Snapshot-transaction percentiles, lock
//!     failures, fetch and pack-refs times.
//!   engine_bench replay <git|native> <source-clone> <workdir> <snapshots>
//!     threshold 2: import the whole history of HEAD, then N one-file snapshots (a change sealed every 100), then the
//!     store's own maintenance (git: pack-refs and repack keeping unreachable objects); sizes at each step.
//!   engine_bench synth <workdir> <commits>
//!     threshold 4: a synthetic linear history of N commits on a 100-file tree, made with `git fast-import`.
//!   engine_bench readspeed <git|native> <synthetic-repo> <workdir>
//!     threshold 4: import it, then time an ancestors revset (count) and a 1,000-entry log, cold and warm.
//!
//!   engine_bench foldfetch <workdir> <keep-refs> [snapshots]
//!     the keep-ref fetch gate: a git-backend store gets K keep refs in packed-refs (as after K snapshots), fetch
//!     from a local bare remote is timed, the store folds its keep refs into the archive chain, fetch is timed again,
//!     then S one-file snapshots are timed with the store's durable publishes and the store is checked.
//!
//! The source clone is only read. Everything is written under <workdir>, which must not exist.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use loom_vcs_core::engine::{BackendKind, Identity, Provenance, Repo as Store, Rev, StoreOptions};

fn opts() -> StoreOptions {
    StoreOptions {
        identity: Identity { name: "Bench".into(), email: "bench@example.com".into() },
        fixed_time: None,
        id_seed: None,
        keep: Default::default(),
    }
}

fn prov(who: &str) -> Provenance {
    [("loom.agent".to_string(), who.to_string()), ("loom.via".to_string(), "bench".to_string())].into()
}

fn kind(arg: &str) -> BackendKind {
    match arg {
        "git" => BackendKind::Git,
        #[cfg(feature = "native-store")]
        "native" => BackendKind::Native,
        other => panic!("unknown backend {other}"),
    }
}

fn is_native(k: BackendKind) -> bool {
    k != BackendKind::Git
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
    let native = is_native(k);
    let tip = if native {
        store.export_git_to(&Rev::Bookmark("trunk"), &target).unwrap()
    } else {
        store.export_git(&Rev::Bookmark("trunk")).unwrap()
    };
    let export = t.elapsed();
    let check_repo = if native { target.clone() } else { store.git_dir() };
    let out = Command::new("git").arg("--git-dir").arg(&check_repo).args(["rev-list", &tip]).output().unwrap();
    let back: Vec<String> = String::from_utf8(out.stdout).unwrap().lines().map(str::to_string).collect();
    println!(
        "| {kind_arg} | history of {} commits | import {:.1} s | export {:.1} s | tip id equal: {} | every commit id equal: {} |",
        ids.len(),
        import.as_secs_f64(),
        export.as_secs_f64(),
        tip == imported.commit_id || native && tip == ids[0],
        back == ids
    );
}

fn git_in(dir: &Path, args: &[&str]) -> std::process::Output {
    let out = Command::new("git").arg("--git-dir").arg(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    out
}

fn git_text(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git_in(dir, args).stdout).unwrap().trim().to_string()
}

fn dir_bytes(dir: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let Ok(meta) = e.metadata() else { continue };
            if meta.is_dir() {
                stack.push(e.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1e6
}

/// Adds `n` keep refs to the store's packed-refs, each naming its own commit, as jj's git backend would after `n`
/// snapshots: sibling commits on top of `base`, written by `git fast-import` into one pack.
fn add_keep_refs(git_dir: &Path, base: &str, n: usize) {
    use std::io::Write as _;
    let marks = git_dir.join("bench-marks");
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["fast-import", "--quiet", "--done"])
        .arg(format!("--export-marks={}", marks.display()))
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut w = std::io::BufWriter::new(child.stdin.take().unwrap());
        for i in 1..=n {
            let msg = format!("snapshot {i}\n");
            write!(
                w,
                "commit refs/loom/bench/keep-source\nmark :{i}\ncommitter Bench <bench@example.com> {} +0000\ndata {}\n{msg}from {base}\n\n",
                1_700_000_000 + i,
                msg.len()
            )
            .unwrap();
        }
        writeln!(w, "done").unwrap();
    }
    assert!(child.wait().unwrap().success());
    let marks = std::fs::read_to_string(&marks).unwrap();
    let packed_path = git_dir.join("packed-refs");
    let mut lines: Vec<String> = std::fs::read_to_string(&packed_path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with('#'))
        .map(str::to_string)
        .collect();
    for line in marks.lines() {
        let id = line.split(' ').nth(1).unwrap();
        lines.push(format!("{id} refs/jj/keep/{id}"));
    }
    lines.sort_by(|a, b| a.split(' ').nth(1).cmp(&b.split(' ').nth(1)));
    let mut out = String::from("# pack-refs with: peeled fully-peeled sorted \n");
    for l in lines {
        out.push_str(&l);
        out.push('\n');
    }
    std::fs::write(&packed_path, out).unwrap();
}

fn timed_fetch(store_git: &Path, remote: &Path, negotiation_tips: bool) -> f64 {
    // A new commit on the remote, so every fetch has something to bring.
    let branch = git_text(remote, &["symbolic-ref", "HEAD"]);
    let head = git_text(remote, &["rev-parse", &branch]);
    let tree = git_text(remote, &["rev-parse", &format!("{branch}^{{tree}}")]);
    let new = git_text(remote, &["commit-tree", &tree, "-p", &head, "-m", "remote work"]);
    git_in(remote, &["update-ref", &branch, &new]);
    let mut args = vec!["-c", "protocol.file.allow=always", "fetch", "--quiet", "--no-tags"];
    if negotiation_tips {
        args.push("--negotiation-tip=refs/remotes/origin/*");
    }
    let remote_s = remote.display().to_string();
    args.push(&remote_s);
    args.push("+refs/heads/*:refs/remotes/origin/*");
    let t = Instant::now();
    git_in(store_git, &args);
    ms(t.elapsed())
}

fn writeload(kind_arg: &str, source: &Path, work: &Path, actors: usize, per: usize, keep_refs: usize) {
    let k = kind(kind_arg);
    std::fs::create_dir_all(work).unwrap();
    let store_dir = work.join("store");
    let store = Store::init(&store_dir, k, &opts()).unwrap();
    let t = Instant::now();
    let imported = store.import_git_ref(source, "HEAD", "trunk", &prov("bench")).unwrap();
    println!("| {kind_arg} | import HEAD | {:.0} ms |", ms(t.elapsed()));
    let git = store.git_dir();
    let remote = work.join("remote.git");
    let mut fetch_report = String::new();
    if k == BackendKind::Git {
        let base = imported.commit_id.clone();
        if keep_refs > 0 {
            let t = Instant::now();
            add_keep_refs(&git, &base, keep_refs);
            println!(
                "| git | {keep_refs} keep refs written (fast-import + packed-refs) | {:.1} s | packed-refs {:.1} MB |",
                t.elapsed().as_secs_f64(),
                mb(std::fs::metadata(git.join("packed-refs")).unwrap().len())
            );
        }
        Command::new("git")
            .args(["clone", "--quiet", "--bare", "--no-local"])
            .arg(source)
            .arg(&remote)
            .status()
            .unwrap();
        let remote_s = remote.display().to_string();
        git_in(
            &git,
            &[
                "-c",
                "protocol.file.allow=always",
                "fetch",
                "--quiet",
                "--no-tags",
                &remote_s,
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        let tip = timed_fetch(&git, &remote, true);
        let all = timed_fetch(&git, &remote, false);
        fetch_report = format!("before load: fetch with negotiation tips {tip:.0} ms, without {all:.0} ms");
        println!("| git | {fetch_report} |");
    }

    let mut wcs = vec![];
    let t = Instant::now();
    for a in 0..actors {
        let name = format!("actor{a}");
        let dir = work.join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        store.add_working_copy(&name, &dir, Some(&Rev::Bookmark("trunk")), &prov("bench")).unwrap();
        wcs.push((name, dir));
    }
    println!("| {kind_arg} | {actors} working copies made | {:.1} s |", t.elapsed().as_secs_f64());
    let ops_before = store.oplog(usize::MAX).unwrap().len();
    drop(store);

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let maintenance = (k == BackendKind::Git).then(|| {
        let stop = stop.clone();
        let git = git.clone();
        std::thread::spawn(move || {
            let (mut runs, mut failures, mut longest) = (0, 0, 0.0f64);
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(10));
                let t = Instant::now();
                let out = Command::new("git").arg("--git-dir").arg(&git).args(["pack-refs", "--all"]).output().unwrap();
                longest = longest.max(ms(t.elapsed()));
                runs += 1;
                if !out.status.success() {
                    failures += 1;
                    eprintln!("pack-refs failed: {}", String::from_utf8_lossy(&out.stderr));
                }
            }
            (runs, failures, longest)
        })
    });

    let exe = std::env::current_exe().unwrap();
    let t = Instant::now();
    let children: Vec<_> = wcs
        .iter()
        .map(|(name, dir)| {
            Command::new(&exe)
                .args([
                    "actor",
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
    let mut crashed = 0;
    for mut c in children {
        crashed += usize::from(!c.wait().unwrap().success());
    }
    let wall = t.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let maint = maintenance.map(|h| h.join().unwrap());

    let mut times = vec![];
    let mut errors = vec![];
    for (_, dir) in &wcs {
        let log = std::fs::read_to_string(dir.with_extension("times")).unwrap_or_default();
        for line in log.lines() {
            match line.strip_prefix("ERR ") {
                Some(e) => errors.push(e.to_string()),
                None => times.push(Duration::from_micros(line.parse().unwrap())),
            }
        }
    }
    times.sort();
    let store = Store::open(&store_dir, &opts()).unwrap();
    let mut lost = 0;
    for (name, dir) in &wcs {
        let on_disk = std::fs::read_to_string(dir.join("ACTOR.txt")).unwrap_or_default();
        let saved = store.read_file(&Rev::WorkingCopy(name), "ACTOR.txt").unwrap().unwrap_or_default();
        lost += usize::from(String::from_utf8_lossy(&saved) != on_disk);
    }
    println!(
        "| {kind_arg} | {actors} actors x {per} snapshots | wall {:.1} s | {:.1} snapshots/s | ok {} | failed {} | actor processes crashed {crashed} | working copies whose last edit is missing {lost} | ops added {} |",
        wall.as_secs_f64(),
        times.len() as f64 / wall.as_secs_f64(),
        times.len(),
        errors.len(),
        store.oplog(usize::MAX).unwrap().len() - ops_before,
    );
    if !times.is_empty() {
        println!(
            "| {kind_arg} | snapshot transaction | mean {:.1} ms | p50 {:.1} | p95 {:.1} | p99 {:.1} | max {:.1} |",
            times.iter().map(|d| ms(*d)).sum::<f64>() / times.len() as f64,
            percentile(&times, 0.5),
            percentile(&times, 0.95),
            percentile(&times, 0.99),
            ms(*times.last().unwrap())
        );
    }
    for e in errors.iter().take(5) {
        println!("| {kind_arg} | error | {e} |");
    }
    if let Some((runs, failures, longest)) = maint {
        println!(
            "| git | pack-refs --all every 10 s during the load | runs {runs} | failed {failures} | longest {longest:.0} ms |"
        );
        let t = Instant::now();
        git_in(&git, &["pack-refs", "--all"]);
        let pack = ms(t.elapsed());
        let tip = timed_fetch(&git, &remote, true);
        let all = timed_fetch(&git, &remote, false);
        println!(
            "| git | after load: pack-refs --all {pack:.0} ms | fetch with negotiation tips {tip:.0} ms, without {all:.0} ms | {fetch_report} |"
        );
    }
    print_stats(&format!("{kind_arg} after load"), &store);
}

fn actor(kind_arg: &str, store_dir: &Path, name: &str, dir: &Path, n: usize) {
    use std::io::Write as _;
    let _ = kind(kind_arg);
    let mut log = std::fs::File::create(dir.with_extension("times")).unwrap();
    let store = match Store::open(store_dir, &opts()) {
        Ok(s) => s,
        Err(e) => {
            writeln!(log, "ERR open: {e}").unwrap();
            return;
        }
    };
    for i in 0..n {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("ACTOR.txt")).unwrap();
        writeln!(f, "actor edit {i}").unwrap();
        drop(f);
        let t = Instant::now();
        match store.snapshot(name, dir, &prov(name)) {
            Ok(_) => writeln!(log, "{}", t.elapsed().as_micros()).unwrap(),
            Err(e) => writeln!(log, "ERR {e}").unwrap(),
        }
    }
}

fn replay(kind_arg: &str, source: &Path, work: &Path, n: usize) {
    let k = kind(kind_arg);
    std::fs::create_dir_all(work).unwrap();
    let store_dir = work.join("store");
    let store = Store::init(&store_dir, k, &opts()).unwrap();
    let t = Instant::now();
    store.import_git_ref(source, "HEAD", "trunk", &prov("bench")).unwrap();
    let commits = store.ancestor_count(&Rev::Bookmark("trunk")).unwrap() - 1;
    println!(
        "| {kind_arg} | adopt: import history of HEAD ({commits} commits) | {:.1} s | store {:.1} MB |",
        t.elapsed().as_secs_f64(),
        mb(dir_bytes(&store_dir))
    );
    print_stats(&format!("{kind_arg} after adopt"), &store);
    let adopted = dir_bytes(&store_dir);
    let wc = work.join("wc");
    std::fs::create_dir_all(&wc).unwrap();
    store.add_working_copy("main", &wc, Some(&Rev::Bookmark("trunk")), &prov("bench")).unwrap();
    store.snapshot("main", &wc, &prov("bench")).unwrap();
    let files = tracked_text_files(&wc, 200);
    let t = Instant::now();
    let mut times = Vec::with_capacity(n);
    for i in 0..n {
        edit(&files[(i * 7) % files.len()], i);
        let s = Instant::now();
        store.snapshot("main", &wc, &prov("bench")).unwrap();
        times.push(s.elapsed());
        if i % 100 == 99 {
            store.describe("main", &format!("change {}", i / 100), &prov("bench")).unwrap();
            store.new_change("main", &prov("bench")).unwrap();
        }
    }
    times.sort();
    let raw = dir_bytes(&store_dir);
    println!(
        "| {kind_arg} | {n} snapshots | {:.1} s | p50 {:.1} ms | p99 {:.1} ms | store {:.1} MB (+{:.1} MB) |",
        t.elapsed().as_secs_f64(),
        percentile(&times, 0.5),
        percentile(&times, 0.99),
        mb(raw),
        mb(raw - adopted)
    );
    print_stats(&format!("{kind_arg} after {n} snapshots"), &store);
    drop(store);
    if k == BackendKind::Git {
        let git = store_dir.join("git");
        let t = Instant::now();
        git_in(&git, &["pack-refs", "--all"]);
        git_in(&git, &["repack", "-a", "-d", "-q", "--keep-unreachable"]);
        println!(
            "| git | maintenance: pack-refs --all + repack -a -d --keep-unreachable | {:.1} s |",
            t.elapsed().as_secs_f64()
        );
    }
    let store = Store::open(&store_dir, &opts()).unwrap();
    store.snapshot("main", &wc, &prov("bench")).unwrap();
    let kept = dir_bytes(&store_dir);
    let git_part = dir_bytes(&store_dir.join("git"));
    let op_part = dir_bytes(&store_dir.join("repo/op_store"));
    let index_part = dir_bytes(&store_dir.join("repo/index"));
    println!(
        "| {kind_arg} | steady state after {n} snapshots | store {:.1} MB | of which git/ {:.1} MB, op store {:.1} MB, index {:.1} MB, commit store {:.1} MB |",
        mb(kept),
        mb(git_part),
        mb(op_part),
        mb(index_part),
        mb(dir_bytes(&store_dir.join("repo/store")))
    );
    print_stats(&format!("{kind_arg} steady state"), &store);
}

fn synth(work: &Path, n: usize) {
    use std::io::Write as _;
    std::fs::create_dir_all(work).unwrap();
    let repo = work.join("synth.git");
    Command::new("git").args(["init", "--quiet", "--bare", "--initial-branch=main"]).arg(&repo).status().unwrap();
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(&repo)
        .args(["fast-import", "--quiet", "--done"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let t = Instant::now();
    {
        let mut w = std::io::BufWriter::new(child.stdin.take().unwrap());
        for i in 0..n {
            let msg = format!("commit {i}\n\nA synthetic change to one file.\n");
            write!(
                w,
                "commit refs/heads/main\ncommitter Synth <synth@example.com> {} +0000\ndata {}\n{msg}",
                1_600_000_000 + i as i64 * 60,
                msg.len()
            )
            .unwrap();
            if i == 0 {
                for f in 0..100 {
                    let body = format!("file {f}\n");
                    write!(w, "M 100644 inline d{}/f{}.txt\ndata {}\n{body}\n", f / 10, f % 10, body.len()).unwrap();
                }
            } else {
                let f = i % 100;
                let body = format!("file {f}\nversion {i}\n");
                write!(w, "M 100644 inline d{}/f{}.txt\ndata {}\n{body}\n", f / 10, f % 10, body.len()).unwrap();
            }
        }
        writeln!(w, "done").unwrap();
    }
    assert!(child.wait().unwrap().success());
    println!(
        "| synth | {n} commits on a 100-file tree | {:.1} s | repo {:.1} MB |",
        t.elapsed().as_secs_f64(),
        mb(dir_bytes(&repo))
    );
}

fn readspeed(kind_arg: &str, source: &Path, work: &Path) {
    let k = kind(kind_arg);
    std::fs::create_dir_all(work).unwrap();
    let store_dir = work.join("store");
    let store = Store::init(&store_dir, k, &opts()).unwrap();
    let t = Instant::now();
    store.import_git_ref(source, "refs/heads/main", "trunk", &prov("bench")).unwrap();
    println!(
        "| {kind_arg} | import synthetic history | {:.1} s | store {:.1} MB |",
        t.elapsed().as_secs_f64(),
        mb(dir_bytes(&store_dir))
    );
    drop(store);
    let measure = |label: &str, f: &dyn Fn(&Store) -> usize| {
        let store = Store::open(&store_dir, &opts()).unwrap();
        let t = Instant::now();
        let n = f(&store);
        let cold = ms(t.elapsed());
        let mut warm = vec![];
        for _ in 0..7 {
            let t = Instant::now();
            assert_eq!(f(&store), n);
            warm.push(t.elapsed());
        }
        warm.sort();
        println!(
            "| {kind_arg} | {label} | result {n} | first after open {cold:.1} ms | warm median {:.1} ms | warm min {:.1} ms |",
            ms(warm[warm.len() / 2]),
            ms(warm[0])
        );
    };
    measure("ancestors(trunk), evaluated and counted", &|s| s.ancestor_count(&Rev::Bookmark("trunk")).unwrap());
    measure("log of 1,000 entries, each commit read", &|s| s.log(&Rev::Bookmark("trunk"), 1000).unwrap().len());
}

fn foldfetch(work: &Path, keep_refs: usize, snaps: usize) {
    std::fs::create_dir_all(work).unwrap();
    let remote = work.join("remote.git");
    Command::new("git").args(["init", "--quiet", "--bare"]).arg(&remote).status().unwrap();
    let empty = String::from_utf8(
        Command::new("git")
            .arg("--git-dir")
            .arg(&remote)
            .args(["hash-object", "-t", "tree", "-w", "--stdin"])
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let base = git_text(&remote, &["commit-tree", &empty, "-m", "base"]);
    git_in(&remote, &["update-ref", "refs/heads/main", &base]);
    git_in(&remote, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let store = Store::init(&work.join("store"), BackendKind::Git, &opts()).unwrap();
    let git = store.git_dir();
    timed_fetch(&git, &remote, true);
    let t = Instant::now();
    add_keep_refs(&git, &base, keep_refs);
    println!(
        "| git | {keep_refs} keep refs written (fast-import + packed-refs) | {:.1} s | packed-refs {:.1} MB |",
        t.elapsed().as_secs_f64(),
        mb(std::fs::metadata(git.join("packed-refs")).map(|m| m.len()).unwrap_or(0))
    );
    let store = Store::open(&work.join("store"), &opts()).unwrap();
    let fetches = |label: &str| {
        let tips: Vec<String> = (0..3).map(|_| format!("{:.0}", timed_fetch(&git, &remote, true))).collect();
        let all: Vec<String> = (0..3).map(|_| format!("{:.0}", timed_fetch(&git, &remote, false))).collect();
        println!(
            "| git | {label} | fetch ms with negotiation tips {} | without {} | keep refs {} |",
            tips.join(" / "),
            all.join(" / "),
            store.keep_ref_count().unwrap()
        );
    };
    fetches("before fold");
    let t = Instant::now();
    let report = store.fold_keep_refs().unwrap();
    println!(
        "| git | fold | {:.1} s | {} keep refs into {} archive commits | packed-refs {:.1} MB |",
        t.elapsed().as_secs_f64(),
        report.folded,
        report.archive_commits,
        mb(std::fs::metadata(git.join("packed-refs")).map(|m| m.len()).unwrap_or(0))
    );
    fetches("after fold");
    let t = Instant::now();
    let fsck = store.fsck(loom_vcs_core::engine::FsckDepth::Sample).unwrap();
    println!(
        "| git | fsck sample after fold | {:.1} s | commits {} | problems {} |",
        t.elapsed().as_secs_f64(),
        fsck.commits,
        fsck.problems.len()
    );
    if snaps > 0 {
        let wc = work.join("wc");
        std::fs::create_dir_all(&wc).unwrap();
        store.add_working_copy("w", &wc, None, &prov("bench")).unwrap();
        let mut times = vec![];
        for i in 0..snaps {
            std::fs::write(wc.join("f.txt"), format!("{i}\n")).unwrap();
            let t = Instant::now();
            store.snapshot("w", &wc, &prov("bench")).unwrap();
            times.push(t.elapsed());
        }
        times.sort();
        let mean = times.iter().map(|d| ms(*d)).sum::<f64>() / times.len() as f64;
        println!(
            "| git | {snaps} one-file snapshots, durable publish | mean {mean:.1} ms | p50 {:.1} | p95 {:.1} | p99 {:.1} | max {:.1} |",
            percentile(&times, 0.50),
            percentile(&times, 0.95),
            percentile(&times, 0.99),
            ms(*times.last().unwrap())
        );
    }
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
        Some("writeload") => writeload(
            &args[2],
            Path::new(&args[3]),
            Path::new(&args[4]),
            args[5].parse().unwrap(),
            args[6].parse().unwrap(),
            args.get(7).map_or(0, |n| n.parse().unwrap()),
        ),
        Some("actor") => actor(&args[2], Path::new(&args[3]), &args[4], Path::new(&args[5]), args[6].parse().unwrap()),
        Some("replay") => replay(&args[2], Path::new(&args[3]), Path::new(&args[4]), args[5].parse().unwrap()),
        Some("synth") => synth(Path::new(&args[2]), args[3].parse().unwrap()),
        Some("readspeed") => readspeed(&args[2], Path::new(&args[3]), Path::new(&args[4])),
        Some("foldfetch") => {
            foldfetch(Path::new(&args[2]), args[3].parse().unwrap(), args.get(4).map_or(0, |n| n.parse().unwrap()))
        }
        Some("crash") => crash_child(&args[2], Path::new(&args[3]), &args[4], Path::new(&args[5])),
        _ => {
            eprintln!(
                "usage: engine_bench snapshots|history|writeload|replay|readspeed <git|native> ... | synth <workdir> <commits>"
            );
            std::process::exit(2);
        }
    }
}
