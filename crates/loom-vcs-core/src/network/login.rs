//! Finding the person's login for an HTTPS host where they already keep it: git's credential helpers (the system
//! keychain, Git Credential Manager, or a host's CLI set up as one, such as `gh auth setup-git`). No host's own tool
//! is asked directly.
//!
//! git is found only in absolute `PATH` entries, so nothing planted in a working copy runs with the person's
//! environment, and every lookup has a deadline.
//!
//! A login is only ever read. loom-vcs never stores, approves or rejects one: git would erase a saved login from the
//! person's keychain after a single refusal, and a refusal from a misconfigured remote must not cost them their login.

use std::ffi::OsStr;
use std::io::{Read, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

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

/// A user name and password or token for one host.
#[derive(Debug)]
pub(crate) struct Login {
    /// The lines git's credential protocol answers with: `username=...` and `password=...`.
    answer: Secret,
    /// The password alone, to take out of any text that might repeat it.
    password: Secret,
}

/// Longest login handed to git. It goes through a pipe that nobody reads until git starts, so it must fit the pipe's
/// buffer.
const MAX_ANSWER: usize = 8 * 1024;

impl Login {
    pub(super) fn new(username: &[u8], password: Secret) -> Result<Self> {
        let unsafe_byte = |b: &u8| *b == b'\n' || *b == b'\r' || *b == 0;
        if username.iter().any(unsafe_byte) || password.expose().iter().any(unsafe_byte) {
            return Err(Error::Refused(
                "the login your git credential helper gave holds a line break or NUL; it was not used".into(),
            ));
        }
        let mut answer = Vec::with_capacity(username.len() + password.expose().len() + 20);
        answer.extend_from_slice(b"username=");
        answer.extend_from_slice(username);
        answer.extend_from_slice(b"\npassword=");
        answer.extend_from_slice(password.expose());
        answer.push(b'\n');
        let answer = Secret(answer);
        if answer.expose().len() > MAX_ANSWER {
            return Err(Error::Refused(
                "the login your git credential helper gave is longer than 8 KiB; it was not used".into(),
            ));
        }
        Ok(Self { answer, password })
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

/// The person's token for a git host's review API: the password of the login their credential helper keeps for the
/// host's web origin. It is only ever put in the `Authorization` header of a request to that host's API, so unlike a
/// [`Login`] it has no form git reads.
pub(crate) struct ApiToken(Secret);

impl ApiToken {
    /// The value of the `Authorization` header that carries it.
    pub(crate) fn bearer(&self) -> Secret {
        let mut header = b"Bearer ".to_vec();
        header.extend_from_slice(self.0.expose());
        Secret(header)
    }

    /// `text` with the token taken out.
    pub(crate) fn redact(&self, text: &str) -> String {
        match std::str::from_utf8(self.0.expose()) {
            Ok(token) if !token.is_empty() => text.replace(token, "<login>"),
            _ => text.to_string(),
        }
    }
}

impl std::fmt::Debug for ApiToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiToken(..)")
    }
}

/// The person's API token for the host whose web origin is `https://<host>`, asked of their credential helpers as for
/// a browser login, whatever transport git uses for the remote: a remote reached over ssh still has its token kept
/// under the host's https origin, which is where `gh auth setup-git` and Git Credential Manager keep it.
pub(crate) fn find_api_token(network: &Network, git_dir: &Path, host: &str) -> Result<Option<ApiToken>> {
    let question = Question { protocol: "https", host, path: None, username: None };
    Ok(find(network, git_dir, &question)?.map(|login| ApiToken(login.password)))
}

/// What a login is asked for: a protocol, a host (with its port, if any), and the path or the user name when known.
pub(crate) struct Question<'a> {
    pub(crate) protocol: &'a str,
    pub(crate) host: &'a str,
    pub(crate) path: Option<&'a str>,
    pub(crate) username: Option<&'a str>,
}

/// The person's login for a remote, or `None` when they keep none for it: `git credential fill` with their own git
/// configuration, what plain `git push` would be given. The git is the one the store runs. An environment without a
/// `PATH` (`Network::isolated`) has no login.
pub(crate) fn find(network: &Network, git_dir: &Path, question: &Question<'_>) -> Result<Option<Login>> {
    if network.var("PATH").is_none() {
        return Ok(None);
    }
    let Some(git) = super::program_on(&crate::git_cmd::search_path(), "git") else { return Ok(None) };
    crate::git_cmd::refuse_risky_config(git_dir)?;
    let mut cmd = lookup_command(network, &git);
    cmd.arg("--git-dir").arg(git_dir).args(["-c", "core.askPass=", "credential", "fill"]);
    let Question { protocol, host, path, username } = question;
    let mut input = format!("protocol={protocol}\nhost={host}\n");
    input.extend(path.map(|path| format!("path={path}\n")));
    input.extend(username.map(|username| format!("username={username}\n")));
    input.push('\n');
    let Some(answer) = run(cmd, input.as_bytes(), network)? else { return Ok(None) };
    let (mut username, mut password) = (None, None);
    for line in answer.expose().split(|b| *b == b'\n') {
        if let Some(value) = line.strip_prefix(b"username=") {
            username = Some(value);
        } else if let Some(value) = line.strip_prefix(b"password=") {
            password = Some(Secret(value.to_vec()));
        }
    }
    match (username, password) {
        (Some(username), Some(password)) if !password.expose().is_empty() => Login::new(username, password).map(Some),
        _ => Ok(None),
    }
}

/// A command run with the person's environment, minus anything that would make it prompt, trace or point git at
/// another repository, and with only the absolute entries of their `PATH`, through which git finds a helper named
/// `git-credential-<name>`.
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
        .env("PATH", crate::git_cmd::absolute_entries(network.var("PATH").unwrap_or_default()))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never");
    cmd
}

/// Most a lookup may print. More is not a login.
const MAX_OUTPUT: usize = MAX_ANSWER + 1024;

/// Runs a lookup and returns what it printed, or `None` when it found nothing (any failure). One that does not finish
/// in time is stopped with everything it started, and is an error: a helper waiting for someone must not hold up a
/// fetch or push, and the remote's lock, for good. Its output is read on a thread of its own that is left behind
/// after the deadline, so a process that escaped the stop and still holds the pipe cannot hold the lookup.
fn run(mut cmd: Command, input: &[u8], network: &Network) -> Result<Option<Secret>> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io("looking up a login")(e)),
    };
    // A few hundred bytes, well inside a pipe's buffer. A helper that does not read them only makes the write fail.
    let _ = child.stdin.take().expect("piped stdin").write_all(input);
    let stdout = child.stdout.take().expect("piped stdout");
    let (sender, printed) = std::sync::mpsc::channel();
    std::thread::spawn(move || sender.send(read_bounded(stdout)));
    let deadline = Instant::now() + network.lookup_timeout;
    let timed_out = || {
        Error::Unavailable(format!(
            "your git credential helper did not answer within {} s. It may be waiting for you: a locked keychain, a \
             fingerprint or a sign-in prompt. Unlock or answer it, then try again",
            network.lookup_timeout.as_secs()
        ))
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                stop(&mut child);
                return Err(timed_out());
            }
            Err(e) => {
                stop(&mut child);
                return Err(Error::io("looking up a login")(e));
            }
        }
    };
    let printed = printed.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(|_| timed_out())?;
    Ok(printed.filter(|_| status.success()))
}

/// Reads all of `reader` into a buffer that never moves, so no copy of a login is left behind unwiped. `None` when
/// there is more than `MAX_OUTPUT`, or reading fails.
fn read_bounded(mut reader: impl Read) -> Option<Secret> {
    let mut out = Secret(vec![0; MAX_OUTPUT]);
    let mut len = 0;
    loop {
        match reader.read(&mut out.0[len..]) {
            Ok(0) => break,
            Ok(read) => len += read,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
        if len == MAX_OUTPUT {
            return None;
        }
    }
    out.0.truncate(len);
    Some(out)
}

/// Stops a lookup and every process it started.
fn stop(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = i32::try_from(child.id()) {
        // SAFETY: kill only sends a signal; the group is the child's own, made at spawn.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_never_shows_in_debug_output() {
        let login = Login::new(b"someone", Secret(b"hunter2-token".to_vec())).unwrap();
        let shown = format!("{login:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert_eq!(login.answer().expose(), b"username=someone\npassword=hunter2-token\n");
        assert_eq!(login.redact("fatal: hunter2-token refused"), "fatal: <login> refused");
    }

    #[test]
    fn a_login_that_would_add_lines_to_git_s_credential_protocol_is_refused() {
        for (user, password) in [(&b"a\nhost=evil"[..], &b"p"[..]), (b"a", b"p\nhost=evil"), (b"a", b"p\0")] {
            assert!(Login::new(user, Secret(password.to_vec())).is_err());
        }
        let long = vec![b'x'; MAX_ANSWER];
        assert!(Login::new(b"a", Secret(long)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_lookup_is_never_held_by_a_process_that_escaped_its_stop_and_keeps_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("escaped.pid");
        // The helper exits at once; its child leaves the process group, keeps stdout, and outlives the deadline.
        let script = format!(
            "perl -e 'setpgrp(0, 0); open(my $f, \">\", \"{}\"); print $f $$; close $f; sleep 600' & exit 0",
            pid_file.display()
        );
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        let network = Network::isolated().with_lookup_timeout(Duration::from_secs(1));
        let outcome = run(cmd, b"", &network);
        if let Ok(pid) = std::fs::read_to_string(&pid_file) {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
        assert!(
            matches!(outcome, Err(Error::Unavailable(ref m)) if m.contains("did not answer within 1 s")),
            "{outcome:?}"
        );
    }

    #[test]
    fn nothing_is_looked_up_without_a_path_to_look_on() {
        let dir = tempfile::tempdir().unwrap();
        let question = Question { protocol: "https", host: "example.com", path: Some("r.git"), username: None };
        assert!(find(&Network::isolated(), dir.path(), &question).unwrap().is_none());
    }
}
