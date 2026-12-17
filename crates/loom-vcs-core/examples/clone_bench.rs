//! Spike S2/S3/S4 measurements: how fast each clone method makes a working copy from a seed, and what it costs.
//!
//!   clone_bench <seed-dir> <out-dir> [runs]
//!   clone_bench limit <out-dir> <max>    clone one 64 KiB file until the file system refuses (per-block limits)
//!
//! The seed is only read. Every clone goes into <out-dir> (which must not exist) and is removed at the end; nothing
//! else is touched. Prints one table row per method and thread count.

use std::path::Path;
use std::time::Instant;

use loom_vcs_core::wc::clone::{self, Method};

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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("limit") {
        return limit(Path::new(&args[2]), args[3].parse().unwrap());
    }
    let (Some(seed), Some(out)) = (args.get(1), args.get(2)) else {
        eprintln!("usage: clone_bench <seed-dir> <out-dir> [runs]");
        std::process::exit(2);
    };
    let runs: usize = args.get(3).map_or(3, |r| r.parse().unwrap());
    let (seed, out) = (Path::new(seed), Path::new(out));
    std::fs::create_dir(out).expect("the output directory must not exist");
    let (files, bytes) = count(seed);
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    println!("seed: {files} files, {:.2} GB; {cores} cores; ladder {:?}", bytes as f64 / 1e9, clone::ladder());
    println!("| method | threads | run | seconds | entries | private MB | free-disk drop MB |");
    let mut plans: Vec<(Method, usize)> = vec![];
    for method in clone::ladder() {
        match method {
            Method::Copy => plans.push((method, cores)),
            Method::BtrfsSnapshot => plans.push((method, 1)),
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
                        stats.entries
                    );
                }
                Err(e) => println!("| {} | {threads} | {run} | failed: {e} | | | |", method.name()),
            }
            // Only this run's own clone is removed; the seed is never written.
            if dst.symlink_metadata().is_ok() {
                std::fs::remove_dir_all(&dst).expect("removing this run's clone");
            }
            if method == Method::Copy {
                break;
            }
        }
    }
    std::fs::remove_dir(out).expect("removing the empty output directory");
}
