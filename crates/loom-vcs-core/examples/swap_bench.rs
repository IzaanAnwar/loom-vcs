//! What a copy on real disk costs at the sizes people work at, measured with the machine's load beside each result.
//!
//!   swap_bench walk <scratch-dir> [files] [runs]
//!       A copy of `files` small files (10,000 by default) in a scratch folder. Each run changes one file and saves
//!       the copy, which walks every file; prints the full first read and each run's walk.
//!
//! The scratch directory must not exist; everything the bench makes is inside it and is left there for a look.

#[cfg(unix)]
fn main() {
    use std::path::Path;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |i: usize, default: usize| args.get(i).map_or(default, |n| n.parse().expect("a number"));
    match args.first().map(String::as_str) {
        Some("walk") => {
            disk::walk(Path::new(args.get(1).expect("a scratch directory")), number(2, 10_000), number(3, 15))
        }
        _ => {
            eprintln!("usage: swap_bench walk <scratch-dir> [files] [runs]");
            std::process::exit(2);
        }
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("swap_bench measures copies on macOS and Linux");
}

#[cfg(unix)]
mod disk {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use loom_vcs_core::lanes::engine::Lanes;
    use loom_vcs_core::lanes::history::{ChangeTree, File, History};
    use loom_vcs_core::lanes::ids::ChangeId;
    use loom_vcs_core::lanes::lane::Lane;
    use loom_vcs_core::lanes::memory::MemoryHistory;
    use loom_vcs_core::wc::disk::{DiskBackend, Settings};

    pub fn walk(scratch: &Path, files: usize, runs: usize) {
        std::fs::create_dir(scratch).expect("the scratch directory must not exist");
        for dir in ["copies", "areas"] {
            std::fs::create_dir(scratch.join(dir)).unwrap();
        }
        let mut history = MemoryHistory::new();
        let mut backend = DiskBackend::new(Settings::new(scratch.join("copies"), scratch.join("areas")));
        let change = ChangeId::new(b"bench").unwrap();
        let edits: Vec<(String, Option<File>)> = (0..files)
            .map(|i| {
                (
                    format!("d{:03}/f{i:05}.rs", i / 100),
                    Some(File::normal(format!("// file {i}\n").repeat(40).into_bytes())),
                )
            })
            .collect();
        let empty = history.trees_mut().empty_tree().unwrap();
        let tree = history.trees_mut().edit(&empty, &edits).unwrap();
        history.set_change(&change, ChangeTree::One(tree));
        let (copy, _) = Lanes::new(&mut history, &mut backend).create("bench", &change).unwrap();
        let lane: Lane = Lanes::new(&mut history, &mut backend).lane(copy).unwrap();
        let root = DiskBackend::path_of(&lane.place).unwrap();

        let mut save = || {
            let started = Instant::now();
            Lanes::new(&mut history, &mut backend).update(copy).unwrap();
            started.elapsed()
        };
        let first = save();
        // The files were written within a second of that read, so one more read well after them lets the next walks
        // trust what it saw.
        std::thread::sleep(Duration::from_millis(1100));
        let settle = save();
        let mut walks = vec![];
        for run in 0..runs {
            std::fs::write(root.join(format!("d000/f{:05}.rs", run % 100)), format!("// changed {run}\n")).unwrap();
            walks.push(save());
        }
        walks.sort();
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        println!("files {files}; load {}", load());
        println!("first full read {:.1} ms; read after the granule {:.1} ms", ms(first), ms(settle));
        println!(
            "walk with one change, {runs} runs: median {:.1} ms, p90 {:.1} ms, min {:.1} ms, max {:.1} ms",
            ms(walks[runs / 2]),
            ms(walks[runs * 9 / 10]),
            ms(walks[0]),
            ms(walks[runs - 1])
        );
    }

    /// The one-, five- and fifteen-minute load averages.
    fn load() -> String {
        let mut loads = [0f64; 3];
        // SAFETY: `loads` holds the three values asked for.
        let got = unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) };
        if got != 3 {
            return "unknown".into();
        }
        format!("{:.2} {:.2} {:.2}", loads[0], loads[1], loads[2])
    }
}
