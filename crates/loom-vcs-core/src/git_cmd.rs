//! The only way loom-vcs runs the `git` program: on a store it owns, with every code-running setting switched off.
//!
//! git runs hooks, fsmonitor commands, filters, pagers, editors, credential helpers and `ssh` commands named in its
//! configuration. A store's configuration is written by loom-vcs alone, but system and global configuration are not,
//! so they are ignored entirely and each risky setting is forced off on the command line.

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::error::{Error, Result};
use crate::network::Access;

const HARDENING: &[&str] = &[
    "core.fsmonitor=false",
    "core.hooksPath=/dev/null",
    "core.pager=cat",
    "core.editor=false",
    "core.sshCommand=false",
    "core.askPass=",
    "credential.helper=",
    "diff.external=",
    "protocol.ext.allow=never",
    "gc.auto=0",
    "maintenance.auto=false",
    // Everything git writes is flushed before it gets its name.
    "core.fsync=all",
    "core.fsyncMethod=fsync",
    // What it receives is kept as a pack, never unpacked into loose objects.
    "transfer.unpackLimit=1",
];

/// Settings that run a program, pull in more configuration, or change where git connects and with which login; a store
/// whose own config names any is refused.
const FORBIDDEN_CONFIG: &[&str] = &[
    "filter.",
    "core.gitproxy",
    "include.",
    "includeif.",
    "core.fsmonitor",
    "core.hookspath",
    "url.",
    "http.",
    "credential.",
];

/// Builds a hardened `git` command for the bare repository `git_dir`.
pub fn command(git_dir: &Path) -> Result<Command> {
    refuse_risky_config(git_dir)?;
    crate::fault::note_git_call(|| format!("--git-dir {}", git_dir.display()));
    let mut cmd = Command::new("git");
    for setting in HARDENING {
        cmd.arg("-c").arg(setting);
    }
    cmd.arg("--git-dir").arg(git_dir);
    cmd.env_clear()
        .env("PATH", search_path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", if cfg!(windows) { "NUL" } else { "/dev/null" })
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("LC_ALL", "C");
    if let Some(home) = std::env::var_os("HOME") {
        cmd.env("HOME", home);
    }
    cmd.stdin(Stdio::null());
    Ok(cmd)
}

/// The `PATH` git and the programs it starts are found on: this process's, without empty, `.` or relative entries,
/// which would find a program planted in whatever directory git runs in.
pub(crate) fn search_path() -> std::ffi::OsString {
    absolute_entries(&std::env::var_os("PATH").unwrap_or_default())
}

/// The absolute entries of a `PATH`, in order.
pub(crate) fn absolute_entries(path: &OsStr) -> std::ffi::OsString {
    let absolute: Vec<_> = std::env::split_paths(path).filter(|dir| dir.is_absolute()).collect();
    std::env::join_paths(absolute).unwrap_or_default()
}

/// Runs a hardened git command and returns its output; a non-zero exit is an error carrying git's message.
pub fn run<I, S>(git_dir: &Path, args: I) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_with_input(git_dir, args, b"")
}

/// Like `run`, with `input` on the command's standard input.
pub fn run_with_input<I, S>(git_dir: &Path, args: I, input: &[u8]) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let out = attempt(git_dir, args, input)?;
    if !out.status.success() {
        return Err(Error::Engine {
            context: "git".into(),
            message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }
    Ok(out)
}

/// Like `run_with_input`, for a caller that reads what git says when it fails.
pub fn attempt<I, S>(git_dir: &Path, args: I, input: &[u8]) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    crate::fault::journal_git(git_dir, || output(command(git_dir)?, args, input))
}

/// Like `attempt`, for a command that talks to a remote: it may use that remote's transport and the person's login
/// for it, and nothing else.
pub(crate) fn attempt_remote<I, S>(git_dir: &Path, access: &Access, args: I, input: &[u8]) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    crate::fault::journal_git(git_dir, || {
        let mut cmd = command(git_dir)?;
        access.configure(&mut cmd)?;
        output(cmd, args, input)
    })
}

fn output<I, S>(mut cmd: Command, args: I, input: &[u8]) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    cmd.args(args);
    crate::fault::note_git_call(|| {
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
    });
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(Error::io("running git"))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    // Written from its own thread: git may fill its output pipe before it has read all of a long input.
    std::thread::scope(|scope| {
        // A git that stops reading early reports why on stderr, which is the error worth returning.
        scope.spawn(move || std::io::Write::write_all(&mut stdin, input));
        child.wait_with_output()
    })
    .map_err(Error::io("running git"))
}

pub(crate) fn refuse_risky_config(git_dir: &Path) -> Result<()> {
    let config = git_dir.join("config");
    let text = match std::fs::read_to_string(&config) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io(config.display())(e)),
    };
    let mut section = String::new();
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix('[') {
            let name = rest.trim_end_matches(']').trim();
            section = match name.split_once(' ') {
                Some((head, _)) => format!("{}.", head.to_ascii_lowercase()),
                None => format!("{}.", name.to_ascii_lowercase()),
            };
            if FORBIDDEN_CONFIG.iter().any(|f| f.ends_with('.') && section == *f) {
                return Err(Error::Refused(format!(
                    "{} has a [{name}] section, which could run programs or change where git connects",
                    config.display()
                )));
            }
            continue;
        }
        let key = line.split('=').next().unwrap_or("").trim().to_ascii_lowercase();
        if key.is_empty() || key.starts_with('#') || key.starts_with(';') {
            continue;
        }
        let full = format!("{section}{key}");
        if FORBIDDEN_CONFIG.iter().any(|f| !f.ends_with('.') && full == *f) {
            return Err(Error::Refused(format!(
                "{} sets {full}, which could run programs or change where git connects",
                config.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bare(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config"), config).unwrap();
        dir
    }

    #[test]
    fn a_store_config_that_runs_programs_is_refused() {
        for config in [
            "[core]\n\tfsmonitor = /tmp/x\n",
            "[core]\n  hooksPath = /tmp/hooks\n",
            "[filter \"lfs\"]\n\tclean = evil\n",
            "[include]\n\tpath = /tmp/other\n",
            "[includeIf \"gitdir:/\"]\n\tpath = /tmp/other\n",
            "[core]\n\tgitProxy = evil\n",
            "[url \"https://elsewhere.example/\"]\n\tinsteadOf = https://github.com/\n",
            "[http]\n\tsslVerify = false\n",
            "[credential]\n\thelper = store\n",
        ] {
            let dir = bare(config);
            assert!(matches!(command(dir.path()), Err(Error::Refused(_))), "not refused: {config}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn git_is_searched_for_only_in_absolute_directories() {
        let path = OsStr::new(":.:bin:/usr/bin::../x:/bin:");
        assert_eq!(absolute_entries(path), "/usr/bin:/bin");
        let searched = search_path();
        assert!(std::env::split_paths(&searched).all(|dir| dir.is_absolute()), "{searched:?}");
        assert_eq!(searched, absolute_entries(&std::env::var_os("PATH").unwrap_or_default()));
    }

    #[test]
    fn a_plain_store_config_is_accepted() {
        let dir = bare("[core]\n\tbare = true\n\trepositoryformatversion = 0\n");
        assert!(command(dir.path()).is_ok());
    }
}
