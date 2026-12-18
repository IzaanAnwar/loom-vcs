//! Reaching remotes on other machines, on any git host: which transport a URL names, the person's login for it, and
//! what the hardened git is given to use them.
//!
//! - HTTPS: the login comes from where the person keeps it (`login`) and reaches git through a pipe that only git's
//!   credential helper reads. It is never in a file, an argument, the environment, a URL or a message.
//! - SSH: the person's `ssh`, keys, agent and `~/.ssh/config`, with prompts off, host keys checked against
//!   `known_hosts` and never added, and nothing forwarded.
//!
//! Redirects are not followed: a login for one host is never handed to another.

mod login;
mod url;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

use self::login::Login;
pub(crate) use self::url::Endpoint;
use crate::error::Result;

/// The person's environment that logins, the ssh agent and proxies are found through. Variable values are never
/// shown, as they may hold tokens.
#[derive(Clone)]
pub struct Network {
    vars: Vec<(OsString, OsString)>,
    ssh_config: Option<PathBuf>,
}

impl Network {
    /// The environment of this process: what plain git run from here would use.
    pub fn from_process() -> Self {
        Self { vars: std::env::vars_os().collect(), ssh_config: None }
    }

    /// Exactly these variables, for a program that runs pushes for others under an environment of its own.
    pub fn with_env<K: Into<OsString>, V: Into<OsString>>(vars: impl IntoIterator<Item = (K, V)>) -> Self {
        Self { vars: vars.into_iter().map(|(k, v)| (k.into(), v.into())).collect(), ssh_config: None }
    }

    /// Nothing from any environment: no login, no ssh agent, no proxy. Remotes on this disk still work.
    pub fn isolated() -> Self {
        Self { vars: vec![], ssh_config: None }
    }

    /// An ssh configuration file read in place of the person's `~/.ssh/config`.
    pub fn with_ssh_config(mut self, path: impl Into<PathBuf>) -> Self {
        self.ssh_config = Some(path.into());
        self
    }

    fn var(&self, name: &str) -> Option<&OsStr> {
        self.vars.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_os_str())
    }

    fn vars(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.vars.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }
}

impl std::fmt::Debug for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = self.vars.iter().map(|(k, _)| k.to_string_lossy()).collect();
        f.debug_struct("Network").field("vars", &names).field("ssh_config", &self.ssh_config).finish()
    }
}

/// Variables git, curl and ssh read for a network call, passed on from the person's environment: the home directory
/// (where curl finds `.netrc`), proxies, extra certificate authorities and the ssh agent. git's own configuration of them is ignored with the rest of the global
/// configuration.
const PASSED_ON: &[&str] = &[
    "HOME",
    "SSH_AUTH_SOCK",
    "http_proxy",
    "https_proxy",
    "HTTPS_PROXY",
    "all_proxy",
    "ALL_PROXY",
    "no_proxy",
    "NO_PROXY",
    "GIT_SSL_CAINFO",
    "GIT_SSL_CAPATH",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// ssh as loom-vcs runs it: never prompts, never trusts or records a host key it does not already have, forwards
/// nothing and runs no local command. Given before the person's configuration, so these win over it.
const SSH_OPTIONS: &[&str] = &[
    "BatchMode=yes",
    "StrictHostKeyChecking=yes",
    "UpdateHostKeys=no",
    "ForwardAgent=no",
    "ForwardX11=no",
    "ClearAllForwardings=yes",
    "PermitLocalCommand=no",
    "ConnectTimeout=30",
];

/// Whether an https login can reach git here without being exposed: through an inherited descriptor, which needs a
/// unix system. Elsewhere https works for repositories that need no login.
const HANDS_OVER_LOGINS: bool = cfg!(unix);

/// The descriptor git's credential helper reads the login from. git and its transport programs pass it down without
/// knowing of it.
#[cfg(unix)]
const LOGIN_FD: i32 = 3;

/// The credential helper for `LOGIN_FD`. git calls it with `get`, `store` or `erase`; only `get` answers, so nothing
/// is stored and nothing is erased anywhere.
#[cfg(unix)]
const LOGIN_HELPER: &str = "!f() { test \"$1\" != get || cat <&3; }; f";

/// What a git command that talks to one remote is given: that remote's transport, and the person's login for it.
pub(crate) struct Access {
    endpoint: Endpoint,
    login: Option<Login>,
    env: Vec<(OsString, OsString)>,
    ssh_command: Option<String>,
}

impl Access {
    /// Looks up the person's login for an HTTPS endpoint; `git_dir` is the store's own repository.
    pub(crate) fn new(network: &Network, git_dir: &Path, endpoint: Endpoint) -> Result<Self> {
        let login = match &endpoint {
            Endpoint::Http { host, path, .. } if HANDS_OVER_LOGINS => login::find(network, git_dir, host, path)?,
            Endpoint::Local(_) | Endpoint::Http { .. } | Endpoint::Ssh { .. } => None,
        };
        let env = PASSED_ON
            .iter()
            .filter_map(|name| network.var(name).map(|value| (OsString::from(name), value.to_os_string())))
            .collect();
        let ssh_command = matches!(endpoint, Endpoint::Ssh { .. }).then(|| ssh_command(network.ssh_config.as_deref()));
        Ok(Self { endpoint, login, env, ssh_command })
    }

    /// Lets the hardened git command `cmd` use this remote, and only this remote's transport. Called before the
    /// subcommand's own arguments.
    pub(crate) fn configure(&self, cmd: &mut Command) -> Result<()> {
        let protocol = self.endpoint.protocol();
        let mut settings = vec!["protocol.allow=never".to_string(), format!("protocol.{protocol}.allow=always")];
        if let Some(ssh) = &self.ssh_command {
            settings.extend([format!("core.sshCommand={ssh}"), "ssh.variant=ssh".into()]);
        }
        if let Endpoint::Http { .. } = self.endpoint {
            settings.push("http.followRedirects=false".into());
        }
        for setting in settings {
            cmd.arg("-c").arg(setting);
        }
        cmd.env_remove("HOME").envs(self.env.iter().map(|(k, v)| (k, v)));
        #[cfg(unix)]
        if let Some(login) = &self.login {
            hand_over(cmd, login)?;
        }
        Ok(())
    }

    /// `text` with the login taken out, for a message built from what git or a remote said.
    pub(crate) fn redact(&self, text: &str) -> String {
        self.login.as_ref().map_or_else(|| text.to_string(), |login| login.redact(text))
    }

    /// What to do about a failure git described in `stderr`, when it is about the login or the host's identity.
    pub(crate) fn advice(&self, stderr: &str) -> Option<String> {
        match &self.endpoint {
            Endpoint::Local(_) => None,
            Endpoint::Http { host, .. } => self.http_advice(host, stderr),
            Endpoint::Ssh { user, host } => ssh_advice(user.as_deref(), host, stderr),
        }
    }

    fn http_advice(&self, host: &str, stderr: &str) -> Option<String> {
        let says = |marks: &[&str]| marks.iter().any(|mark| stderr.contains(mark));
        let log_in = host_login_hint(host);
        if says(&["returned error: 30", "redirect"]) {
            return Some(format!(
                "{host} sent the request to another address; the repository may have moved. loom-vcs does not \
                 follow redirects with a login: use the repository's current URL"
            ));
        }
        let refused = says(&["Authentication failed", "returned error: 401", "could not read Username"]);
        let forbidden = says(&["returned error: 403", "Permission to", "denied to", "not authorized", "Forbidden"]);
        let missing = says(&["Repository not found", "returned error: 404"]);
        match &self.login {
            None if !HANDS_OVER_LOGINS && (refused || forbidden || missing) => Some(format!(
                "{host} asked for a login, and loom-vcs cannot yet hand an https login to git on this system. Use the \
                 repository's SSH URL"
            )),
            None if refused || forbidden => Some(format!(
                "{host} asked for a login, and none is kept for it in your git credential helper or the GitHub CLI. \
                 {log_in}, or use the repository's SSH URL"
            )),
            None if missing => Some(format!(
                "{host} shows no repository at this URL without a login. Check the URL; if the repository is \
                 private, {}",
                lowercase_first(&log_in)
            )),
            Some(login) if refused => Some(format!(
                "{host} refused the login from {}; it may have expired or been revoked. {log_in} again. loom-vcs \
                 never changes a saved login",
                login.source
            )),
            Some(login) if forbidden || missing => Some(format!(
                "the login from {} cannot reach this repository on {host}: it does not exist, or the login lacks \
                 access to it. Check the URL, and that the login may read and write the repository",
                login.source
            )),
            _ => None,
        }
    }
}

/// How the person stores a login for `host`, by the host's own tools where it has them.
fn host_login_hint(host: &str) -> String {
    let general = "store a login with your git credential helper (`git credential approve`, or your host's CLI)";
    match host {
        "github.com" => format!("Run `gh auth login`, or {general}"),
        "gitlab.com" => format!("Run `glab auth login`, or {general}"),
        _ => format!("S{}", &general[1..]),
    }
}

fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map(|first| first.to_lowercase().chain(chars).collect()).unwrap_or_default()
}

fn ssh_advice(user: Option<&str>, host: &str, stderr: &str) -> Option<String> {
    let target = user.map_or_else(|| host.to_string(), |user| format!("{user}@{host}"));
    if stderr.contains("Host key verification failed") || stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        return Some(format!(
            "the SSH host key of {host} is not in your known_hosts, or has changed. loom-vcs never adds or replaces \
             host keys: run `ssh -T {target}` yourself, check the fingerprint against the one {host} publishes, and \
             accept it"
        ));
    }
    if stderr.contains("Permission denied (") {
        return Some(format!(
            "{host} refused every SSH key offered. Load your key into the agent (`ssh-add`), name it in \
             ~/.ssh/config, or add its public key to your account on {host}"
        ));
    }
    None
}

fn ssh_command(config: Option<&Path>) -> String {
    let mut command = String::from("ssh");
    for option in SSH_OPTIONS {
        command.push_str(" -o ");
        command.push_str(option);
    }
    if let Some(config) = config {
        command.push_str(" -F ");
        command.push_str(&shell_quoted(&config.to_string_lossy()));
    }
    command
}

/// `text` as one word for the shell git runs `core.sshCommand` with.
fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Gives git's credential helper the login on `LOGIN_FD`, from a pipe filled before git starts.
#[cfg(unix)]
fn hand_over(cmd: &mut Command, login: &Login) -> Result<()> {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::os::unix::process::CommandExt as _;

    use crate::error::Error;

    let (reader, mut writer) = std::io::pipe().map_err(Error::io("making a pipe for the login"))?;
    writer.write_all(login.answer().expose()).map_err(Error::io("handing over the login"))?;
    drop(writer);
    let reader = OwnedFd::from(reader);
    let fd = reader.as_raw_fd();
    let inherit = move || {
        let _owned = &reader;
        // SAFETY: dup2 and fcntl are async-signal-safe and only touch descriptors of the child.
        let done = unsafe { if fd == LOGIN_FD { libc::fcntl(fd, libc::F_SETFD, 0) } else { libc::dup2(fd, LOGIN_FD) } };
        if done < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }
    };
    // SAFETY: the closure only calls async-signal-safe functions between fork and exec.
    unsafe { cmd.pre_exec(inherit) };
    cmd.arg("-c").arg("credential.helper=").arg("-c").arg(format!("credential.helper={LOGIN_HELPER}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_login_reaches_git_in_no_argument_and_no_variable() {
        use super::login::{LoginSource, Secret};

        let password = "tok-never-in-argv";
        let login = Login::new(b"someone", Secret(password.as_bytes().to_vec()), LoginSource::CredentialHelper);
        let endpoint = Endpoint::parse("https://git.example.com/o/r.git").unwrap();
        let access = Access { endpoint, login: Some(login.unwrap()), env: vec![], ssh_command: None };
        let mut cmd = Command::new("git");
        access.configure(&mut cmd).unwrap();
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.contains(&format!("credential.helper={LOGIN_HELPER}")), "{args:?}");
        assert!(args.contains(&"http.followRedirects=false".to_string()), "{args:?}");
        let shown = format!("{args:?} {:?}", cmd.get_envs().collect::<Vec<_>>());
        assert!(!shown.contains(password) && !shown.contains("someone"), "{shown}");
        assert_eq!(access.redact(&format!("remote said {password}")), "remote said <login>");
    }

    #[test]
    fn variable_values_never_show_in_debug_output() {
        let network = Network::with_env([("GITHUB_TOKEN", "ghp_hunter2"), ("HOME", "/home/x")]);
        let shown = format!("{network:?}");
        assert!(shown.contains("GITHUB_TOKEN") && !shown.contains("hunter2"), "{shown}");
    }

    #[test]
    fn ssh_never_prompts_trusts_new_host_keys_or_forwards_and_quotes_its_config_path() {
        let command = ssh_command(Some(Path::new("/tmp/it's here/config")));
        for option in ["BatchMode=yes", "StrictHostKeyChecking=yes", "UpdateHostKeys=no", "ForwardAgent=no"] {
            assert!(command.contains(&format!("-o {option}")), "{command}");
        }
        assert!(command.ends_with(r"-F '/tmp/it'\''s here/config'"), "{command}");
        assert!(command.find("-o").unwrap() < command.find("-F").unwrap());
    }

    #[test]
    fn only_the_remote_s_own_transport_is_allowed_and_only_listed_variables_pass() {
        let network = Network::with_env([("SSH_AUTH_SOCK", "/agent"), ("AWS_SECRET_ACCESS_KEY", "x")]);
        let dir = tempfile::tempdir().unwrap();
        let endpoint = Endpoint::parse("git@git.example.com:o/r.git").unwrap();
        let access = Access::new(&network, dir.path(), endpoint).unwrap();
        let mut cmd = Command::new("git");
        access.configure(&mut cmd).unwrap();
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.contains(&"protocol.allow=never".to_string()), "{args:?}");
        assert!(args.contains(&"protocol.ssh.allow=always".to_string()), "{args:?}");
        assert!(!args.iter().any(|a| a.starts_with("credential.helper")), "{args:?}");
        let envs: Vec<_> = cmd.get_envs().filter(|(_, v)| v.is_some()).map(|(k, _)| k.to_owned()).collect();
        assert_eq!(envs, vec![OsString::from("SSH_AUTH_SOCK")]);
    }

    #[test]
    fn advice_names_the_host_s_own_login_command_and_otherwise_stays_general() {
        assert!(host_login_hint("github.com").starts_with("Run `gh auth login`"));
        assert!(host_login_hint("gitlab.com").starts_with("Run `glab auth login`"));
        let general = host_login_hint("git.example.com");
        assert!(general.starts_with("Store a login with your git credential helper"), "{general}");
        let ssh = ssh_advice(Some("git"), "bitbucket.org", "Host key verification failed.").unwrap();
        assert!(ssh.contains("ssh -T git@bitbucket.org"), "{ssh}");
        assert!(ssh_advice(None, "h", "Connection refused").is_none());
    }
}
