//! A child process for crash tests of copies on disk: runs one lane operation over a journaled history and real
//! directories, one step at a time, and is killed or paused at the point `LOOM_VCS_KILL_AT` or `LOOM_VCS_PAUSE_AT`
//! names: `lane.<step>` before an operation's step, `prune.<step>` before a prune's, or one of
//! `wc::disk::points::ALL` inside a step (built only with the `test-fault` feature). It also holds a path as another
//! process would, for tests of what loom does while something else uses a generation.
//!
//! Usage: loom-vcs-lane-child <scratch> <create|update|archive|prune> <copy>
//!        loom-vcs-lane-child hold <cwd|descriptor|map|write|hidden|fileport> <path> [bytes]
//!
//! `<scratch>` holds the journal `history`, the copies' folder `copies` and their areas' folder `areas`.

#[cfg(unix)]
#[allow(dead_code, reason = "the crash tests share this journal and also set changes through it")]
mod history;

#[cfg(unix)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let done = match args.as_slice() {
        [_, hold, how, path, bytes @ ..] if hold == "hold" => {
            holding::hold(how, std::path::Path::new(path), bytes.first()).map_err(|e| e.to_string())
        }
        [_, scratch, action, copy] => {
            let copy = loom_vcs_core::lanes::ids::CopyId(copy.parse().expect("a copy number"));
            child::run(std::path::Path::new(scratch), action, copy).map_err(|e| e.to_string())
        }
        _ => {
            eprintln!("usage: loom-vcs-lane-child <scratch> <create|update|archive|prune> <copy>");
            eprintln!("       loom-vcs-lane-child hold <cwd|descriptor|map|write|hidden|fileport> <path> [bytes]");
            std::process::exit(2);
        }
    };
    if let Err(e) = done {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

/// Holding a path as another process would, until this process's input closes.
#[cfg(unix)]
mod holding {
    use std::io::{self, BufRead as _, Write as _};
    use std::os::fd::AsRawFd as _;
    use std::path::Path;

    /// `cwd` works in `path`, `descriptor` keeps it open, `map` maps it shared and read only, `write` maps it shared
    /// and writable and writes `bytes` at its start through the mapping, and `hidden` does as `write` from a process
    /// that made itself non-dumpable, whose descriptors and mappings the kernel lists to no other process. `fileport`
    /// opens it for writing and keeps it only as a macOS fileport, with no descriptor. Says `held` once it holds; then
    /// writes each line it reads at the start of a writable mapping, and says `wrote`.
    pub fn hold(how: &str, path: &Path, bytes: Option<&String>) -> io::Result<()> {
        if how == "hidden" {
            hide()?;
        }
        let mut writable = None;
        let _kept = match how {
            "cwd" => {
                std::env::set_current_dir(path)?;
                None
            }
            "descriptor" => Some(std::fs::File::open(path)?),
            "fileport" => {
                keep_as_fileport(path)?;
                None
            }
            "map" | "write" | "hidden" => {
                writable = map(path, how != "map", bytes.map(String::as_bytes))?;
                None
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("no way to hold by {how:?}"))),
        };
        println!("held");
        io::stdout().flush()?;
        for line in io::stdin().lock().lines() {
            let line = line?;
            if let Some(writable) = &writable {
                writable.write(line.as_bytes());
                println!("wrote");
                io::stdout().flush()?;
            }
        }
        Ok(())
    }

    /// A shared writable mapping of a whole file.
    struct Writable {
        at: *mut u8,
        len: usize,
    }

    impl Writable {
        /// Writes `bytes` at the start of the file through the mapping.
        fn write(&self, bytes: &[u8]) {
            // SAFETY: at most `len` bytes go into the writable mapping of `len` bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.at, bytes.len().min(self.len)) };
        }
    }

    /// Maps the whole file shared, writable if `writes`, and writes `bytes` at its start. The descriptor closes and
    /// the mapping stays until the process exits.
    fn map(path: &Path, writes: bool, bytes: Option<&[u8]>) -> io::Result<Option<Writable>> {
        let file = std::fs::OpenOptions::new().read(true).write(writes).open(path)?;
        let len = usize::try_from(file.metadata()?.len()).unwrap_or(usize::MAX).max(1);
        let prot = if writes { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        // SAFETY: a fresh shared mapping of an open file; nothing else in this process uses the range.
        let at = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, libc::MAP_SHARED, file.as_raw_fd(), 0) };
        if at == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        if !writes {
            return Ok(None);
        }
        let writable = Writable { at: at.cast::<u8>(), len };
        if let Some(bytes) = bytes {
            writable.write(bytes);
        }
        Ok(Some(writable))
    }

    /// Opens `path` for writing, makes a fileport of the descriptor and closes it. The port stays until the process
    /// exits.
    #[cfg(target_os = "macos")]
    fn keep_as_fileport(path: &Path) -> io::Result<()> {
        unsafe extern "C" {
            fn fileport_makeport(fd: libc::c_int, port: *mut u32) -> libc::c_int;
        }
        let file = std::fs::OpenOptions::new().write(true).open(path)?;
        let mut port = 0u32;
        if unsafe { fileport_makeport(file.as_raw_fd(), &raw mut port) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    fn keep_as_fileport(_: &Path) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "only macOS has fileports"))
    }

    #[cfg(target_os = "linux")]
    fn hide() -> io::Result<()> {
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn hide() -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "only Linux makes a process non-dumpable"))
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("copies on disk are built on macOS and Linux");
    std::process::exit(2);
}

#[cfg(unix)]
mod child {
    use std::path::Path;
    use std::sync::Arc;

    use loom_vcs_core::Result;
    use loom_vcs_core::fault::kill_point;
    use loom_vcs_core::lanes::engine::{Lanes, Op, PruneOptions, Pruning};
    use loom_vcs_core::lanes::ids::CopyId;
    use loom_vcs_core::wc::disk::{DiskBackend, Settings};

    use super::history::DurableHistory;

    /// 2100-01-01, in nanoseconds since the Unix epoch: no file a test wrote is too recent for a prune to read.
    const FAR_FUTURE: i128 = 4_102_444_800 * 1_000_000_000;

    /// The settings every process of a crash test uses for `scratch`.
    fn settings(scratch: &Path) -> Settings {
        let mut settings = Settings::new(scratch.join("copies"), scratch.join("areas"));
        settings.now = Arc::new(|| FAR_FUTURE);
        settings
    }

    pub fn run(scratch: &Path, action: &str, copy: CopyId) -> Result<()> {
        let mut history = DurableHistory::open(&scratch.join("history"))?;
        let mut backend = DiskBackend::new(settings(scratch));
        let op = match action {
            "create" => Op::Create,
            "update" => Op::Update,
            "archive" => Op::Archive,
            "prune" => {
                let mut pruning = Pruning::start(&mut history, &mut backend, copy, PruneOptions::default())?;
                loop {
                    if let Some((_, step)) = pruning.at() {
                        kill_point(&format!("prune.{step:?}"));
                    }
                    if !pruning.step()? {
                        return Ok(());
                    }
                }
            }
            _ => panic!("unknown action {action}"),
        };
        let mut lanes = Lanes::new(&mut history, &mut backend);
        let mut run = lanes.start(copy, op)?;
        loop {
            kill_point(&format!("lane.{:?}", run.at()));
            if run.step()?.is_some() {
                return Ok(());
            }
        }
    }
}
