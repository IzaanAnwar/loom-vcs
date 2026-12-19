//! An engine action in another process, which a test can hold at a named point.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};

use loom_vcs_core::fault::PAUSED_AT;

use super::Env;

/// One engine action in another process.
pub struct Other {
    child: Child,
    stderr: BufReader<ChildStderr>,
}

impl Other {
    pub fn run(env: &Env, name: &str, wc: &Path, action: &[&str], faults: &[(&str, &str)]) -> Self {
        Self::run_in(env.store.root(), name, wc, action, faults)
    }

    pub fn run_in(store: &Path, name: &str, wc: &Path, action: &[&str], faults: &[(&str, &str)]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_loom-vcs-crash-child"))
            .args(["git", &store.display().to_string(), name, &wc.display().to_string()])
            .args(action)
            .envs(faults.iter().copied())
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("running the crash child");
        let stderr = BufReader::new(child.stderr.take().unwrap());
        Self { child, stderr }
    }

    /// Starts an action and returns once it waits at `point`.
    pub fn paused(env: &Env, name: &str, wc: &Path, action: &[&str], point: &str, kill_at: Option<&str>) -> Self {
        Self::paused_in(env.store.root(), name, wc, action, point, kill_at)
    }

    pub fn paused_in(store: &Path, name: &str, wc: &Path, action: &[&str], point: &str, kill_at: Option<&str>) -> Self {
        let mut faults = vec![("LOOM_VCS_PAUSE_AT", point)];
        faults.extend(kill_at.map(|at| ("LOOM_VCS_KILL_AT", at)));
        let mut other = Self::run_in(store, name, wc, action, &faults);
        let mut line = String::new();
        other.stderr.read_line(&mut line).unwrap();
        assert_eq!(line, format!("{PAUSED_AT}{point}\n"));
        other
    }

    pub fn go_on(&mut self) {
        let _ = self.child.stdin.take().unwrap().write_all(b"\n");
    }

    pub fn end(mut self) -> (ExitStatus, String) {
        let mut said = String::new();
        self.stderr.read_to_string(&mut said).unwrap();
        (self.child.wait().unwrap(), said)
    }

    /// Gives a process that may have to wait for another one time to finish first.
    pub fn settle(&mut self) {
        for _ in 0..40 {
            if self.child.try_wait().unwrap().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}
