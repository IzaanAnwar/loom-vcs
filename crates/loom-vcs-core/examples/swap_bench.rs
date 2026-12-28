//! What a copy on real disk costs at the sizes people work at, measured with the machine's load beside each result.
//!
//!   swap_bench walk <scratch-dir> [files] [runs]
//!       A copy of `files` small files (10,000 by default) in a scratch folder. Each run changes one file and saves
//!       the copy, which walks every file; prints the first save and each run's walk.
//!
//!   swap_bench swap <scratch-dir> [files] [runs]
//!       The same copy. Each run moves its change by one file and updates the copy: the save, a build of the whole
//!       new generation, its flush, and the exchange that publishes it. The gate is a median of 300 ms at 10,000
//!       files.
//!
//! The scratch directory must not exist; everything the bench makes is inside it and is left there for a look.

#[cfg(unix)]
fn main() {
    use std::path::Path;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |i: usize, default: usize| args.get(i).map_or(default, |n| n.parse().expect("a number"));
    let scratch = || Path::new(args.get(1).expect("a scratch directory"));
    match args.first().map(String::as_str) {
        Some("walk") => disk::walk(scratch(), number(2, 10_000), number(3, 15)),
        Some("swap") => disk::swap(scratch(), number(2, 10_000), number(3, 15)),
        _ => {
            eprintln!("usage: swap_bench walk|swap <scratch-dir> [files] [runs]");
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
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use loom_vcs_core::lanes::engine::Lanes;
    use loom_vcs_core::lanes::history::{ChangeTree, File, History};
    use loom_vcs_core::lanes::ids::{ChangeId, CopyId};
    use loom_vcs_core::lanes::lane::Lane;
    use loom_vcs_core::lanes::memory::MemoryHistory;
    use loom_vcs_core::wc::disk::{DiskBackend, Settings};

    /// A history whose change holds `files` small files, and a copy of it on disk.
    struct Bench {
        history: MemoryHistory,
        backend: DiskBackend,
        change: ChangeId,
        copy: CopyId,
        root: PathBuf,
    }

    impl Bench {
        fn new(scratch: &Path, files: usize) -> Self {
            std::fs::create_dir(scratch).expect("the scratch directory must not exist");
            for dir in ["copies", "areas"] {
                std::fs::create_dir(scratch.join(dir)).unwrap();
            }
            let mut history = MemoryHistory::new();
            let mut backend = DiskBackend::new(Settings::new(scratch.join("copies"), scratch.join("areas")));
            let change = ChangeId::new(b"bench").unwrap();
            let edits: Vec<(String, Option<File>)> = (0..files).map(|i| (path(i), Some(content(i, "file")))).collect();
            let empty = history.trees_mut().empty_tree().unwrap();
            let tree = history.trees_mut().edit(&empty, &edits).unwrap();
            history.set_change(&change, ChangeTree::One(tree));
            let (copy, _) = Lanes::new(&mut history, &mut backend).create("bench", &change).unwrap();
            let lane: Lane = Lanes::new(&mut history, &mut backend).lane(copy).unwrap();
            let root = DiskBackend::path_of(&lane.place).unwrap();
            Self { history, backend, change, copy, root }
        }

        /// One update of the copy, timed.
        fn update(&mut self) -> Duration {
            let started = Instant::now();
            Lanes::new(&mut self.history, &mut self.backend).update(self.copy).unwrap();
            started.elapsed()
        }

        /// Another writer edits one file of the change.
        fn move_change(&mut self, i: usize, run: usize) {
            let head = self.history.head().unwrap();
            let ChangeTree::One(tree) = self.history.change_tree(&head, &self.change).unwrap() else {
                panic!("the change is in conflict")
            };
            let edit = [(path(i), Some(content(run, "moved")))];
            let next = self.history.trees_mut().edit(&tree, &edit).unwrap();
            self.history.set_change(&self.change, ChangeTree::One(next));
        }
    }

    pub fn walk(scratch: &Path, files: usize, runs: usize) {
        let mut bench = Bench::new(scratch, files);
        let first = bench.update();
        let mut walks = vec![];
        for run in 0..runs {
            std::fs::write(bench.root.join(path(run % 100)), format!("// changed {run}\n")).unwrap();
            walks.push(bench.update());
        }
        println!("files {files}; load {}", load());
        println!("first save {:.1} ms", ms(first));
        report("walk with one change", walks);
    }

    pub fn swap(scratch: &Path, files: usize, runs: usize) {
        let mut bench = Bench::new(scratch, files);
        let mut swaps = vec![];
        for run in 0..runs {
            bench.move_change(run % 100, run);
            swaps.push(bench.update());
        }
        println!("files {files}; load {}", load());
        report("update that builds and publishes", swaps);
    }

    fn path(i: usize) -> String {
        format!("d{:03}/f{i:05}.rs", i / 100)
    }

    fn content(i: usize, what: &str) -> File {
        File::normal(format!("// {what} {i}\n").repeat(40).into_bytes())
    }

    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }

    fn report(what: &str, mut runs: Vec<Duration>) {
        runs.sort();
        let n = runs.len();
        println!(
            "{what}, {n} runs: median {:.1} ms, p90 {:.1} ms, min {:.1} ms, max {:.1} ms",
            ms(runs[n / 2]),
            ms(runs[n * 9 / 10]),
            ms(runs[0]),
            ms(runs[n - 1])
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
