//! Test fixtures shared by the loom-vcs crates: scratch git repos, local bare remotes, and git hosts on 127.0.0.1
//! reached over HTTP and SSH.
//!
//! Every git command here runs with system and global configuration ignored and fixed dates, so fixtures are the
//! same on every machine and never touch the person's own configuration or repositories.

use std::path::{Path, PathBuf};
use std::process::Command;

pub mod git;
pub mod http;
#[cfg(unix)]
pub mod ssh;

/// A scratch directory removed at the end of the test.
pub fn scratch() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("loom-vcs-test-").tempdir().expect("creating a scratch directory")
}

/// Writes `content` to `root/rel`, creating parent directories.
pub fn write(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("creating parent directories");
    }
    std::fs::write(&path, content).expect("writing a fixture file");
}

/// Reads `root/rel` as text.
pub fn read(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("reading {rel}: {e}"))
}

/// Lists every file under `root` (relative, sorted), skipping nothing.
pub fn list_files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).expect("listing a directory").flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if entry.file_type().expect("file type").is_dir() {
                walk(root, &path, out);
            } else {
                out.push(path.strip_prefix(root).expect("under root").to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut out = vec![];
    walk(root, root, &mut out);
    out
}

/// Path of a program built in this workspace (for crash and concurrency children).
pub fn target_bin(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("current exe");
    let dir = exe.parent().and_then(Path::parent).expect("target dir");
    dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}

/// A `Command` for `program` with the environment cleared down to what tests need.
pub fn clean_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear().env("PATH", std::env::var_os("PATH").unwrap_or_default());
    cmd
}
