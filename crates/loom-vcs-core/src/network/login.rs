//! Finding the person's login for an HTTPS host where they already keep it: git's credential helpers (the system
//! keychain, Git Credential Manager, a host's own CLI), then the GitHub CLI.
//!
//! A login is only ever read. loom-vcs never stores, approves or rejects one: git would erase a saved login from the
//! person's keychain after a single refusal, and a refusal from a misconfigured remote must not cost them their login.

use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::Network;
use crate::error::{Error, Result};

/// Bytes that must not outlive their use: wiped when dropped, never shown.
pub(crate) struct Secret(pub(super) Vec<u8>);

impl Secret {
    pub(crate) fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        for byte in self.0.iter_mut() {
            // SAFETY: `byte` is a valid, aligned, exclusive reference into the vector.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Where a login came from, as said to the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoginSource {
    CredentialHelper,
    GitHubCli,
}

impl std::fmt::Display for LoginSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::CredentialHelper => "your git credential helper",
            Self::GitHubCli => "the GitHub CLI",
        })
    }
}

/// A user name and password or token for one host.
#[derive(Debug)]
pub(crate) struct Login {
    /// The lines git's credential protocol answers with: `username=...` and `password=...`.
    answer: Secret,
    /// The password alone, to take out of any text that might repeat it.
    password: Secret,
    pub(crate) source: LoginSource,
}

/// Longest login handed to git. It goes through a pipe that nobody reads until git starts, so it must fit the pipe's
/// buffer.
const MAX_ANSWER: usize = 8 * 1024;

impl Login {
    pub(super) fn new(username: &[u8], password: Secret, source: LoginSource) -> Result<Self> {
        let unsafe_byte = |b: &u8| *b == b'\n' || *b == b'\r' || *b == 0;
        if username.iter().any(unsafe_byte) || password.expose().iter().any(unsafe_byte) {
            return Err(Error::Refused(format!("the login {source} gave holds a line break or NUL; it was not used")));
        }
        let mut answer = Vec::with_capacity(username.len() + password.expose().len() + 20);
        answer.extend_from_slice(b"username=");
        answer.extend_from_slice(username);
        answer.extend_from_slice(b"\npassword=");
        answer.extend_from_slice(password.expose());
        answer.push(b'\n');
        let answer = Secret(answer);
        if answer.expose().len() > MAX_ANSWER {
            return Err(Error::Refused(format!("the login {source} gave is longer than 8 KiB; it was not used")));
        }
        Ok(Self { answer, password, source })
    }

    /// What a credential helper answers git with. Handed over only where git can inherit a descriptor.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn answer(&self) -> &Secret {
        &self.answer
    }

    /// `text` with the password taken out.
    pub(crate) fn redact(&self, text: &str) -> String {
        match std::str::from_utf8(self.password.expose()) {
            Ok(password) if !password.is_empty() => text.replace(password, "<login>"),
            _ => text.to_string(),
        }
    }
}

/// The person's login for `host` (with its port, if any), or `None` when they keep none for it.
pub(crate) fn find(network: &Network, git_dir: &Path, host: &str, path: &str) -> Result<Option<Login>> {
    if let Some(login) = from_credential_helper(network, git_dir, host, path)? {
        return Ok(Some(login));
    }
    from_github_cli(network, host)
}

/// `git credential fill`, with the person's own git configuration: what plain `git push` would be given.
fn from_credential_helper(network: &Network, git_dir: &Path, host: &str, path: &str) -> Result<Option<Login>> {
    let Some(git) = network.program("git") else { return Ok(None) };
    // Read the store's configuration too; it must not run programs either.
    crate::git_cmd::refuse_risky_config(git_dir)?;
    let mut cmd = lookup_command(network, &git);
    cmd.arg("--git-dir").arg(git_dir).args(["-c", "core.askPass=", "credential", "fill"]);
    let question = format!("protocol=https\nhost={host}\npath={path}\n\n");
    let Some(answer) = run(cmd, question.as_bytes())? else { return Ok(None) };
    let (mut username, mut password) = (None, None);
    for line in answer.expose().split(|b| *b == b'\n') {
        if let Some(value) = line.strip_prefix(b"username=") {
            username = Some(value);
        } else if let Some(value) = line.strip_prefix(b"password=") {
            password = Some(Secret(value.to_vec()));
        }
    }
    match (username, password) {
        (Some(username), Some(password)) if !password.expose().is_empty() => {
            Login::new(username, password, LoginSource::CredentialHelper).map(Some)
        }
        _ => Ok(None),
    }
}

/// `gh auth token`, for a host the GitHub CLI is logged in to. GitHub takes any user name with a token.
fn from_github_cli(network: &Network, host: &str) -> Result<Option<Login>> {
    let Some(gh) = network.program("gh") else { return Ok(None) };
    let mut cmd = lookup_command(network, &gh);
    cmd.args(["auth", "token", "--hostname", host]).env("GH_PROMPT_DISABLED", "1").env("GH_NO_UPDATE_NOTIFIER", "1");
    let Some(out) = run(cmd, b"")? else { return Ok(None) };
    let token = out.expose().trim_ascii();
    if token.is_empty() || token.iter().any(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    Login::new(b"x-access-token", Secret(token.to_vec()), LoginSource::GitHubCli).map(Some)
}

/// A command run with the person's environment, minus anything that would make it prompt, trace or point git at
/// another repository.
fn lookup_command(network: &Network, program: &Path) -> Command {
    let kept = |name: &OsStr| {
        let name = name.to_string_lossy();
        let prompts = name == "GIT_ASKPASS" || name == "SSH_ASKPASS";
        let git_override = name.starts_with("GIT_")
            && !matches!(name.as_ref(), "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM");
        !prompts && !git_override
    };
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .envs(network.vars().filter(|(name, _)| kept(name)))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never");
    cmd
}

/// Runs a lookup and returns what it printed, or `None` when it found nothing (any failure).
fn run(mut cmd: Command, input: &[u8]) -> Result<Option<Secret>> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("looking up a login")(e)),
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    // A helper that stops reading early only makes the write fail; its answer is what counts.
    let out = std::thread::scope(|scope| {
        scope.spawn(move || stdin.write_all(input));
        child.wait_with_output()
    })
    .map_err(Error::io("looking up a login"))?;
    let stdout = Secret(out.stdout);
    Ok(out.status.success().then_some(stdout))
}

impl Network {
    /// Where `name` is on the person's `PATH`; never the `PATH` of this process.
    fn program(&self, name: &str) -> Option<PathBuf> {
        let path = self.var("PATH")?;
        std::env::split_paths(path)
            .map(|dir| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
            .find(|candidate| candidate.is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_never_shows_in_debug_output() {
        let login = Login::new(b"someone", Secret(b"hunter2-token".to_vec()), LoginSource::GitHubCli).unwrap();
        let shown = format!("{login:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert_eq!(login.answer().expose(), b"username=someone\npassword=hunter2-token\n");
        assert_eq!(login.redact("fatal: hunter2-token refused"), "fatal: <login> refused");
    }

    #[test]
    fn a_login_that_would_add_lines_to_git_s_credential_protocol_is_refused() {
        for (user, password) in [(&b"a\nhost=evil"[..], &b"p"[..]), (b"a", b"p\nhost=evil"), (b"a", b"p\0")] {
            assert!(Login::new(user, Secret(password.to_vec()), LoginSource::CredentialHelper).is_err());
        }
        let long = vec![b'x'; MAX_ANSWER];
        assert!(Login::new(b"a", Secret(long), LoginSource::CredentialHelper).is_err());
    }

    #[test]
    fn nothing_is_looked_up_without_a_path_to_look_on() {
        let dir = tempfile::tempdir().unwrap();
        assert!(find(&Network::isolated(), dir.path(), "example.com", "r.git").unwrap().is_none());
    }
}
