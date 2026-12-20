//! A child process for crash tests of copies on disk: runs one lane operation over a journaled history and real
//! directories, one step at a time, and is killed or paused at the point `LOOM_VCS_KILL_AT` or `LOOM_VCS_PAUSE_AT`
//! names: `lane.<step>` before an operation's step, `prune.<step>` before a prune's, or one of
//! `wc::disk::points::ALL` inside a step (built only with the `test-fault` feature).
//!
//! Usage: loom-vcs-lane-child <scratch> <create|update|archive|prune> <copy>
//!
//! `<scratch>` holds the journal `history`, the copies' folder `copies` and their areas' folder `areas`.

#[cfg(unix)]
#[allow(dead_code, reason = "the crash tests share this journal and also set changes through it")]
mod history;

#[cfg(unix)]
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let [_, scratch, action, copy] = args.as_slice() else {
        eprintln!("usage: loom-vcs-lane-child <scratch> <create|update|archive|prune> <copy>");
        std::process::exit(2);
    };
    let copy = loom_vcs_core::lanes::ids::CopyId(copy.parse().expect("a copy number"));
    if let Err(e) = child::run(std::path::Path::new(scratch), action, copy) {
        eprintln!("{e}");
        std::process::exit(1);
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
