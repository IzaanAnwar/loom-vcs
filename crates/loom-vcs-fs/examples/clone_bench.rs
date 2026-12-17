//! Spike S2/S3/S4 measurements: how fast each clone method makes a working copy from a seed, and what it costs.
//!
//!   clone_bench <seed-dir> <out-dir> [runs]          every method of this platform, per thread count
//!   clone_bench wct1 <seed-dir> <out-dir> [runs]     WC-T1: clone plus manifest verification, per-file fallback
//!   clone_bench path <seed-dir> <out-dir> [runs]     the production clone path per split depth, with load
//!   clone_bench seed <dir> <entries>                 write a synthetic seed of tiny files into a new or empty <dir>
//!   clone_bench limit <out-dir> <max>                clone one 64 KiB file until the file system refuses
//!
//! The seed is only read. Every clone goes into <out-dir> (which must not exist) and is removed at the end; nothing
//! else is touched.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use loom_vcs_fs::clone::{self, Method};
use loom_vcs_fs::manifest::{Lister, Manifest};

fn count(dir: &Path) -> (u64, u64) {
    let (mut files, mut bytes) = (0, 0);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                stack.push(e.path());
            } else {
                files += 1;
                bytes += m.len();
            }
        }
    }
    (files, bytes)
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> u64 {
    let c = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str())).unwrap();
    // SAFETY: `c` is a valid path and `s` a valid out-pointer.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    unsafe { libc::statvfs(c.as_ptr(), &mut s) };
    s.f_bavail as u64 * s.f_frsize as u64
}

#[cfg(not(unix))]
fn free_bytes(_: &Path) -> u64 {
    0
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

fn limit(out: &Path, max: usize) {
    std::fs::create_dir(out).expect("the output directory must not exist");
    let src = out.join("block.bin");
    std::fs::write(&src, vec![1u8; 65536]).unwrap();
    let method = clone::ladder()[0];
    let mut made = 0;
    let mut failure = String::from("none");
    for i in 0..max {
        match clone::clone_file(&src, &out.join(format!("c{i}")), method) {
            Ok(()) => made += 1,
            Err(e) => {
                failure = e.to_string();
                break;
            }
        }
    }
    println!("| {} | clones of one block | {made} | first failure: {failure} |", method.name());
    std::fs::remove_dir_all(out).expect("removing this run's clones");
}

/// A deterministic tree shaped like a dependency-heavy repo: about 8.5% directories (70% of them under one `deps`
/// subtree, four children per directory), 3% symlinks, the rest files of 0 to 3,500 bytes, 5% executable.
fn make_seed(root: &Path, entries: usize) {
    // An existing empty directory is accepted so the caller can make the seed a btrfs subvolume first.
    if root.symlink_metadata().is_ok() {
        assert!(std::fs::read_dir(root).unwrap().next().is_none(), "the seed directory must be new or empty");
    } else {
        std::fs::create_dir(root).unwrap();
    }
    let ndirs = (entries * 85 / 1000).max(13);
    let nlinks = entries * 3 / 100;
    let nfiles = entries - ndirs - nlinks;
    let mut dirs: Vec<PathBuf> = vec![root.to_path_buf()];
    for k in 1..=12 {
        dirs.push(root.join(if k == 1 { "deps".to_string() } else { format!("src{k}") }));
    }
    let (mut deps, mut rest): (Vec<usize>, Vec<usize>) = (vec![1], (2..=12).collect());
    for k in 13..ndirs {
        let list = if k % 10 < 7 { &mut deps } else { &mut rest };
        let parent = list[(list.len() - 1) / 4];
        dirs.push(dirs[parent].join(format!("d{k}")));
        list.push(k);
    }
    for d in &dirs[1..] {
        std::fs::create_dir(d).unwrap();
    }
    let dirs = &dirs;
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..cores() {
            s.spawn(|| {
                loop {
                    let j = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if j >= nfiles + nlinks {
                        break;
                    }
                    let mut x =
                        (j as u64).wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    x ^= x >> 29;
                    let dir = &dirs[(j * 7919) % dirs.len()];
                    if j < nfiles {
                        let size = (x % 3500) as usize;
                        let body: Vec<u8> = (0..size).map(|i| b"loom vcs seed \n"[(i + j) % 15]).collect();
                        let path = dir.join(format!("f{j}.txt"));
                        std::fs::write(&path, body).unwrap();
                        #[cfg(unix)]
                        if j % 20 == 0 {
                            use std::os::unix::fs::PermissionsExt as _;
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
                        }
                    } else {
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(format!("../f{}.txt", x % nfiles as u64), dir.join(format!("l{j}")))
                            .unwrap();
                    }
                }
            });
        }
    });
    println!("seed {}: {} directories, {nfiles} files, {nlinks} symlinks", root.display(), ndirs);
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    if v.is_empty() { 0.0 } else { v[v.len() / 2] }
}

fn remove(dst: &Path) {
    // Only this run's own clone is removed; the seed is never written.
    if dst.symlink_metadata().is_ok() {
        std::fs::remove_dir_all(dst).expect("removing this run's clone");
    }
}

/// WC-T1: clone plus verification at the seed's size, the per-file fallback, and the parts each is made of. Runs the
/// platform's ladder, so the same mode measures APFS, btrfs, XFS, ext4 and ReFS.
fn wct1(seed: &Path, out: &Path, runs: usize) {
    std::fs::create_dir(out).expect("the output directory must not exist");
    let n = cores();
    let free_at_start = free_bytes(out);
    let started = Instant::now();
    let manifest = Manifest::scan(seed, n, Lister::Bulk).unwrap();
    let scan_bulk = started.elapsed();
    let started = Instant::now();
    let portable = Manifest::scan(seed, n, Lister::Portable).unwrap();
    let scan_portable = started.elapsed();
    assert_eq!(portable, manifest, "the two listers disagree on the seed");
    let bytes = manifest.encode();
    let started = Instant::now();
    let decoded = Manifest::decode(&bytes).unwrap();
    let decode = started.elapsed();
    assert_eq!(decoded, manifest);
    let sampled = manifest.dirs.values().flatten().filter(|e| e.sample.is_some()).count();
    println!(
        "seed: {} entries in {} directories; {sampled} files sampled; {n} cores; free disk {:.2} GB; ladder {:?}",
        manifest.entry_count(),
        manifest.dirs.len(),
        free_at_start as f64 / 1e9,
        clone::ladder()
    );
    println!(
        "manifest (once per seed): scan bulk {:.0} ms, scan portable {:.0} ms, encoded {:.2} MB, decode {:.0} ms",
        ms(scan_bulk),
        ms(scan_portable),
        bytes.len() as f64 / 1e6,
        ms(decode)
    );
    let mut timed = clone::ladder();
    if cfg!(target_os = "macos") {
        timed.insert(1, Method::TreeClonefile);
    }
    println!("| step | method | threads | run | ms |");
    let mut totals: std::collections::BTreeMap<String, Vec<f64>> = Default::default();
    let mut record = |key: String, run: usize, t: f64| {
        println!("| {key} | {run} | {t:.0} |");
        totals.entry(key).or_default().push(t);
    };
    for run in 0..runs {
        for (i, &method) in timed.iter().enumerate() {
            let dst = out.join(format!("{}-{run}", method.name()));
            let stats = match clone::clone_tree(seed, &dst, method, n) {
                Ok(stats) => stats,
                Err(e) => {
                    if run == 0 {
                        println!("| clone | {} | {n} | - | failed: {e} |", method.name());
                    }
                    remove(&dst);
                    continue;
                }
            };
            let started = Instant::now();
            let v = manifest.verify(&dst, n, Lister::Bulk).unwrap();
            let verify = started.elapsed();
            assert!(v.is_ok(), "{} differs from the seed: {:?}", method.name(), v.mismatches);
            record(format!("clone | {} | {n}", method.name()), run, ms(stats.elapsed));
            record(format!("verify bulk | {} | {n}", method.name()), run, ms(verify));
            record(format!("clone+verify | {} | {n}", method.name()), run, ms(stats.elapsed + verify));
            if i == 0 {
                for (lister, threads) in
                    [(Lister::Bulk, 1), (Lister::Bulk, 4), (Lister::Portable, 1), (Lister::Portable, n)]
                {
                    let started = Instant::now();
                    let v = manifest.verify(&dst, threads, lister).unwrap();
                    assert!(v.is_ok());
                    record(format!("verify {lister:?} | {} | {threads}", method.name()), run, ms(started.elapsed()));
                }
            }
            if run == 0 {
                let private =
                    clone::private_bytes(&dst).ok().flatten().map_or("-".into(), |b| format!("{:.1}", b as f64 / 1e6));
                println!("{}: private MB {private}", method.name());
            }
            remove(&dst);
        }
        // The production path: decode the stored manifest, clone with the ladder, verify.
        let dst = out.join(format!("ladder-{run}"));
        let started = Instant::now();
        let m = Manifest::decode(&bytes).unwrap();
        match clone::clone_verified(seed, &m, &dst, n) {
            Ok(got) => {
                let total = started.elapsed();
                assert!(got.set_aside.is_empty(), "{:?}", got.set_aside);
                record(format!("decode+clone+verify (clone_verified) | {} | {n}", got.method.name()), run, ms(total));
            }
            Err(e) => println!("| clone_verified | - | {n} | {run} | failed: {e} |"),
        }
        remove(&dst);
        for aside in std::fs::read_dir(out).unwrap().flatten() {
            // Set-aside clones are this run's own output; they are listed before removal so a failure is visible.
            println!("set aside during the run: {}", aside.path().display());
            remove(&aside.path());
        }
    }
    for method in [Method::CopyfileClone, Method::Copy] {
        if !clone::methods().contains(&method) {
            continue;
        }
        let dst = out.join(method.name());
        let free_before = free_bytes(out);
        let stats = clone::clone_tree(seed, &dst, method, n).unwrap();
        let drop = free_before.saturating_sub(free_bytes(out)) as f64 / 1e6;
        let v = manifest.verify(&dst, n, Lister::Bulk).unwrap();
        assert!(v.is_ok(), "{:?}", v.mismatches);
        let private =
            clone::private_bytes(&dst).ok().flatten().map_or("-".into(), |b| format!("{:.1}", b as f64 / 1e6));
        record(format!("clone | {} | {n}", method.name()), 0, ms(stats.elapsed));
        println!("{}: private MB {private}, free-disk drop {drop:.0} MB", method.name());
        remove(&dst);
    }
    println!("medians over {runs} runs:");
    for (key, v) in &totals {
        let min = v.iter().copied().fold(f64::MAX, f64::min);
        let max = v.iter().copied().fold(0.0, f64::max);
        println!("| {key} | median {:.0} ms | min {min:.0} | max {max:.0} | n {} |", median(v.clone()), v.len());
    }
    std::fs::remove_dir(out).expect("removing the empty output directory");
}

#[cfg(unix)]
fn load1() -> f64 {
    let mut l = [0f64; 3];
    // SAFETY: `l` has room for the three averages asked for.
    if unsafe { libc::getloadavg(l.as_mut_ptr(), 3) } < 1 { -1.0 } else { l[0] }
}

#[cfg(not(unix))]
fn load1() -> f64 {
    -1.0
}

/// The production clone path at several split depths, each run in a rotated order, with the one-minute load average
/// recorded beside every figure. A clone directly after a large removal is the worst case and is part of each run.
fn path_mode(seed: &Path, out: &Path, runs: usize) {
    std::fs::create_dir(out).expect("the output directory must not exist");
    let n = cores();
    let manifest = Manifest::scan(seed, n, Lister::Bulk).unwrap();
    let bytes = manifest.encode();
    println!("seed: {} entries; {n} cores; default split depth {}", manifest.entry_count(), clone::DEFAULT_SPLIT_DEPTH);
    println!("| step | depth | run | load1 | clone ms | verify ms | total ms |");
    let mut totals: std::collections::BTreeMap<String, Vec<f64>> = Default::default();
    let steps: Vec<Option<usize>> = vec![Some(1), Some(2), Some(3), Some(4), None];
    for run in 0..runs {
        let mut order = steps.clone();
        order.rotate_left(run % steps.len());
        for step in order {
            let dst = out.join(format!("p-{run}"));
            let load = load1();
            match step {
                Some(depth) => {
                    let started = Instant::now();
                    let calls = clone::split_clone(seed, &dst, n, Method::DirClonefile, depth).unwrap();
                    let clone_t = started.elapsed();
                    let started = Instant::now();
                    let v = manifest.verify(&dst, n, Lister::Bulk).unwrap();
                    let verify_t = started.elapsed();
                    assert!(v.is_ok(), "depth {depth}: {:?}", v.mismatches);
                    let total = ms(clone_t + verify_t);
                    println!(
                        "| split clone+verify ({calls} calls) | {depth} | {run} | {load:.1} | {:.0} | {:.0} | {total:.0} |",
                        ms(clone_t),
                        ms(verify_t)
                    );
                    totals.entry(format!("split clone+verify | depth {depth}")).or_default().push(total);
                }
                None => {
                    let started = Instant::now();
                    let m = Manifest::decode(&bytes).unwrap();
                    let got = clone::clone_verified(seed, &m, &dst, n).unwrap();
                    let total = ms(started.elapsed());
                    assert!(got.set_aside.is_empty());
                    println!(
                        "| clone_verified (decode+clone+verify) | default | {run} | {load:.1} | {:.0} | {:.0} | {total:.0} |",
                        ms(got.clone_time),
                        ms(got.verify_time)
                    );
                    totals.entry("clone_verified".into()).or_default().push(total);
                }
            }
            remove(&dst);
        }
    }
    println!("medians over {runs} runs:");
    for (key, v) in &totals {
        let min = v.iter().copied().fold(f64::MAX, f64::min);
        let max = v.iter().copied().fold(0.0, f64::max);
        println!("| {key} | median {:.0} ms | min {min:.0} | max {max:.0} | n {} |", median(v.clone()), v.len());
    }
    std::fs::remove_dir(out).expect("removing the empty output directory");
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("limit") => return limit(Path::new(&args[2]), args[3].parse().unwrap()),
        Some("seed") => return make_seed(Path::new(&args[2]), args[3].parse().unwrap()),
        Some("path") => {
            let runs = args.get(4).map_or(5, |r| r.parse().unwrap());
            return path_mode(Path::new(&args[2]), Path::new(&args[3]), runs);
        }
        Some("wct1") => {
            let runs = args.get(4).map_or(5, |r| r.parse().unwrap());
            return wct1(Path::new(&args[2]), Path::new(&args[3]), runs);
        }
        _ => {}
    }
    let (Some(seed), Some(out)) = (args.get(1), args.get(2)) else {
        eprintln!(
            "usage: clone_bench [wct1] <seed-dir> <out-dir> [runs] | seed <new-dir> <entries> | limit <out> <max>"
        );
        std::process::exit(2);
    };
    let runs: usize = args.get(3).map_or(3, |r| r.parse().unwrap());
    let (seed, out) = (Path::new(seed), Path::new(out));
    std::fs::create_dir(out).expect("the output directory must not exist");
    let (files, bytes) = count(seed);
    let cores = cores();
    println!("seed: {files} files, {:.2} GB; {cores} cores; ladder {:?}", bytes as f64 / 1e9, clone::ladder());
    println!("| method | threads | run | seconds | clone calls | private MB | free-disk drop MB |");
    let mut plans: Vec<(Method, usize)> = vec![];
    for method in clone::methods() {
        match method {
            Method::Copy | Method::TreeClonefile | Method::BtrfsSnapshot => plans.push((method, cores)),
            _ => {
                for t in [1, 4, cores] {
                    if !plans.contains(&(method, t)) {
                        plans.push((method, t));
                    }
                }
            }
        }
    }
    for (method, threads) in plans {
        for run in 0..runs {
            let dst = out.join(format!("{}-{threads}-{run}", method.name()));
            let free_before = free_bytes(out);
            let started = Instant::now();
            let result = clone::clone_tree(seed, &dst, method, threads);
            let secs = started.elapsed().as_secs_f64();
            match result {
                Ok(stats) => {
                    let private = clone::private_bytes(&dst)
                        .ok()
                        .flatten()
                        .map_or("-".into(), |b| format!("{:.1}", b as f64 / 1e6));
                    let drop = free_before.saturating_sub(free_bytes(out)) as f64 / 1e6;
                    println!(
                        "| {} | {threads} | {run} | {secs:.3} | {} | {private} | {drop:.0} |",
                        method.name(),
                        stats.calls
                    );
                }
                Err(e) => println!("| {} | {threads} | {run} | failed: {e} | | | |", method.name()),
            }
            remove(&dst);
            if method == Method::Copy {
                break;
            }
        }
    }
    std::fs::remove_dir(out).expect("removing the empty output directory");
}
