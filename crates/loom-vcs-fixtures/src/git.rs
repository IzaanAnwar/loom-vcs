//! Scratch git repositories driven by the real `git` program, isolated from the machine's configuration.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// A git repository in a scratch directory.
pub struct Repo {
    pub path: PathBuf,
    home: PathBuf,
    /// Seconds since the epoch for the next commit; each commit moves it forward by a minute.
    clock: std::cell::Cell<i64>,
}

impl Repo {
    /// `git init` in `path` (a work tree); `home` holds an empty global configuration.
    pub fn init(path: &Path) -> Self {
        Self::init_with(path, &["init", "--quiet", "--initial-branch=main"])
    }

    /// `git init --bare` in `path`, to act as a local remote.
    pub fn init_bare(path: &Path) -> Self {
        Self::init_with(path, &["init", "--quiet", "--bare", "--initial-branch=main"])
    }

    fn init_with(path: &Path, args: &[&str]) -> Self {
        std::fs::create_dir_all(path).expect("creating the repo directory");
        let home = path.with_extension("home");
        std::fs::create_dir_all(&home).expect("creating the fixture home");
        let repo = Self { path: path.to_path_buf(), home, clock: std::cell::Cell::new(1_700_000_000) };
        repo.git(args);
        // Git for Windows writes a path past the old 260-character limit, as the ref of a long branch name is, only
        // when told to. Elsewhere the setting does nothing.
        repo.git(&["config", "core.longPaths", "true"]);
        repo
    }

    /// Opens an existing repository (a clone made by `clone_to`).
    pub fn open(path: &Path, home_of: &Repo) -> Self {
        Self { path: path.to_path_buf(), home: home_of.home.clone(), clock: std::cell::Cell::new(home_of.clock.get()) }
    }

    pub fn command(&self) -> Command {
        let mut cmd = crate::clean_command("git");
        let date = format!("{} +0000", self.clock.get());
        cmd.current_dir(&self.path)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.home.join("gitconfig"))
            .env("GIT_AUTHOR_NAME", "Fixture Author")
            .env("GIT_AUTHOR_EMAIL", "author@example.com")
            .env("GIT_COMMITTER_NAME", "Fixture Committer")
            .env("GIT_COMMITTER_EMAIL", "committer@example.com")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_TERMINAL_PROMPT", "0");
        cmd
    }

    /// Runs git and returns its output; panics with git's message on failure.
    pub fn git(&self, args: &[&str]) -> Output {
        let out = self.command().args(args).output().expect("running git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        out
    }

    /// Runs git with `stdin` and returns stdout as text.
    pub fn git_stdin(&self, args: &[&str], stdin: &[u8]) -> String {
        use std::io::Write as _;
        let mut child = self
            .command()
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawning git");
        child.stdin.take().expect("stdin").write_all(stdin).expect("writing stdin");
        let out = child.wait_with_output().expect("waiting for git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).expect("utf-8").trim().to_string()
    }

    /// Runs git and returns trimmed stdout.
    pub fn out(&self, args: &[&str]) -> String {
        String::from_utf8(self.git(args).stdout).expect("utf-8").trim().to_string()
    }

    /// Writes files, stages everything and commits; returns the commit id.
    pub fn commit(&self, files: &[(&str, &str)], message: &str) -> String {
        for (rel, content) in files {
            crate::write(&self.path, rel, content);
        }
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "--allow-empty", "-m", message]);
        self.clock.set(self.clock.get() + 60);
        self.out(&["rev-parse", "HEAD"])
    }

    /// The raw bytes of an object.
    pub fn cat(&self, id: &str) -> Vec<u8> {
        let kind = self.out(&["cat-file", "-t", id]);
        self.git(&["cat-file", &kind, id]).stdout
    }
}
