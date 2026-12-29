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
//!   swap_bench tree <scratch-dir> <source-tree> [runs]
//!       A copy of a real tree: its files, `.git` and `target` aside, are the change, and its `target` folder is put
//!       in the copy as the ignored build output a person works beside. Each run moves the change by one file and
//!       updates the copy, as `swap` does, so every build carries the whole build output into the new generation.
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
        Some("tree") => disk::tree(scratch(), Path::new(args.get(2).expect("a source tree")), number(3, 15)),
        _ => {
            eprintln!("usage: swap_bench walk|swap <scratch-dir> [files] [runs]");
            eprintln!("       swap_bench tree <scratch-dir> <source-tree> [runs]");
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
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use loom_vcs_core::lanes::engine::Lanes;
    use loom_vcs_core::lanes::history::{ChangeTree, File, FileKind, History};
    use loom_vcs_core::lanes::ids::{ChangeId, CopyId};
    use loom_vcs_core::lanes::lane::Lane;
    use loom_vcs_core::lanes::memory::MemoryHistory;
    use loom_vcs_core::wc::disk::ignores::IgnoreRules;
    use loom_vcs_core::wc::disk::{DiskBackend, Settings};

    /// A history whose change holds the bench's files, and a copy of it on disk.
    struct Bench {
        history: MemoryHistory,
        backend: DiskBackend,
        change: ChangeId,
        copy: CopyId,
        root: PathBuf,
        /// The change's paths, in the order the runs move them.
        paths: Vec<String>,
    }

    impl Bench {
        fn new(scratch: &Path, files: Vec<(String, File)>) -> Self {
            std::fs::create_dir(scratch).expect("the scratch directory must not exist");
            for dir in ["copies", "areas"] {
                std::fs::create_dir(scratch.join(dir)).unwrap();
            }
            let mut history = MemoryHistory::new();
            let mut settings = Settings::new(scratch.join("copies"), scratch.join("areas"));
            settings.ignores = Arc::new(BuildOutput);
            let mut backend = DiskBackend::new(settings);
            let change = ChangeId::new(b"bench").unwrap();
            let paths = files.iter().map(|(path, _)| path.clone()).collect();
            let edits: Vec<(String, Option<File>)> = files.into_iter().map(|(path, file)| (path, Some(file))).collect();
            let empty = history.trees_mut().empty_tree().unwrap();
            let tree = history.trees_mut().edit(&empty, &edits).unwrap();
            history.set_change(&change, ChangeTree::One(tree));
            let (copy, _) = Lanes::new(&mut history, &mut backend).create("bench", &change).unwrap();
            let lane: Lane = Lanes::new(&mut history, &mut backend).lane(copy).unwrap();
            let root = DiskBackend::path_of(&lane.place).unwrap();
            Self { history, backend, change, copy, root, paths }
        }

        /// One update of the copy, timed.
        fn update(&mut self) -> Duration {
            let started = Instant::now();
            Lanes::new(&mut self.history, &mut self.backend).update(self.copy).unwrap();
            started.elapsed()
        }

        /// One run of `swap`: the change moves by one file and the copy is updated.
        fn swap(&mut self, run: usize) -> Duration {
            self.move_change(run);
            self.update()
        }

        /// Another writer edits one of the change's first hundred files.
        fn move_change(&mut self, run: usize) {
            let head = self.history.head().unwrap();
            let ChangeTree::One(tree) = self.history.change_tree(&head, &self.change).unwrap() else {
                panic!("the change is in conflict")
            };
            let path = self.paths[run % self.paths.len().min(100)].clone();
            let edit = [(path, Some(content(run, "moved")))];
            let next = self.history.trees_mut().edit(&tree, &edit).unwrap();
            self.history.set_change(&self.change, ChangeTree::One(next));
        }
    }

    /// `files` small files, a hundred to a folder.
    fn synthetic(files: usize) -> Vec<(String, File)> {
        (0..files).map(|i| (path(i), content(i, "file"))).collect()
    }

    pub fn walk(scratch: &Path, files: usize, runs: usize) {
        let mut bench = Bench::new(scratch, synthetic(files));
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
        let mut bench = Bench::new(scratch, synthetic(files));
        let swaps = (0..runs).map(|run| bench.swap(run)).collect();
        println!("files {files}; load {}", load());
        report("update that builds and publishes", swaps);
    }

    pub fn tree(scratch: &Path, source: &Path, runs: usize) {
        let mut files = vec![];
        read_tree(source, "", &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let tracked = files.len();
        let mut bench = Bench::new(scratch, files);
        let (outputs, bytes) = copy_tree(&source.join("target"), &bench.root.join("target"));
        let first = bench.update();
        let swaps = (0..runs).map(|run| bench.swap(run)).collect();
        println!("tracked files {tracked}; target files {outputs}, {:.1} MB; load {}", bytes as f64 / 1e6, load());
        println!("first save with the build output in place {:.1} ms", ms(first));
        report("update that builds and publishes", swaps);
    }

    /// Ignores the build output at the root, as the tree's own ignore file does.
    struct BuildOutput;

    impl IgnoreRules for BuildOutput {
        fn chain(&self, _: &str, _: &str, _: &[u8]) -> loom_vcs_core::Result<Arc<dyn IgnoreRules>> {
            Ok(Arc::new(BuildOutput))
        }

        fn ignores(&self, path: &str, _: bool) -> bool {
            path == "target"
        }
    }

    /// Every file and link under `dir`, `.git` and `target` at the root aside, as the change holds them.
    fn read_tree(dir: &Path, rel: &str, files: &mut Vec<(String, File)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().expect("a UTF-8 name");
            if rel.is_empty() && (name == ".git" || name == "target") {
                continue;
            }
            let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                read_tree(&entry.path(), &path, files);
            } else if kind.is_symlink() {
                let target = std::fs::read_link(entry.path()).unwrap();
                let bytes = target.into_os_string().into_encoded_bytes();
                files.push((path, File { kind: FileKind::Symlink, bytes: bytes.into() }));
            } else {
                let executable = entry.metadata().unwrap().permissions().mode() & 0o111 != 0;
                let kind = if executable { FileKind::Executable } else { FileKind::Normal };
                files.push((path, File { kind, bytes: std::fs::read(entry.path()).unwrap().into() }));
            }
        }
    }

    /// Copies `from` to `to` as plain files, folders and links; returns how many files it copied and their bytes.
    fn copy_tree(from: &Path, to: &Path) -> (usize, u64) {
        std::fs::create_dir_all(to).unwrap();
        let (mut files, mut bytes) = (0, 0);
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let (from, to) = (entry.path(), to.join(entry.file_name()));
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                let (n, b) = copy_tree(&from, &to);
                (files, bytes) = (files + n, bytes + b);
            } else if kind.is_symlink() {
                std::os::unix::fs::symlink(std::fs::read_link(&from).unwrap(), &to).unwrap();
            } else {
                bytes += std::fs::copy(&from, &to).unwrap();
                files += 1;
            }
        }
        (files, bytes)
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
