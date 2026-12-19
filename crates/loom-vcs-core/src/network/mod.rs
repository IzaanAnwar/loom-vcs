//! Reaching remotes on other machines, on any git host: which transport a URL names, the person's login for it, and
//! what the hardened git is given to use them.
//!
//! - HTTPS: the login comes from where the person keeps it (`login`) and reaches git through a pipe that only a
//!   credential helper scoped to the remote's own protocol, host and port reads; a proxy or any other host is never
//!   given it. It is never in a file, an argument, the environment, a URL or a message. On Linux another process of
//!   the same user could read the pipe through `/proc` before git does; such a process can read the person's keychain
//!   and git configuration as well, so this adds nothing it could not already reach.
//! - SSH: the person's `ssh`, keys, agent and `~/.ssh/config`, with prompts off, host keys checked against
//!   `known_hosts` and never added, nothing forwarded, and no shared connection that was opened with other settings.
//!
//! Redirects are not followed, and a transfer that stalls is given up.

mod advice;
mod login;
mod url;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(crate) use self::login::{ApiToken, find_api_token};
use self::login::{Login, Question};
pub(crate) use self::url::Endpoint;
use crate::error::Result;

/// The person's environment that logins, the ssh agent and proxies are found through. Variable values are never
/// shown, as they may hold tokens.
#[derive(Clone)]
pub struct Network {
    vars: Vec<(OsString, OsString)>,
    ssh_config: Option<PathBuf>,
    lookup_timeout: Duration,
}

impl Network {
    /// The environment of this process: what plain git run from here would use.
    pub fn from_process() -> Self {
        Self::with_env(std::env::vars_os())
    }

    /// Exactly these variables, for a program that runs pushes for others under an environment of its own.
    pub fn with_env<K: Into<OsString>, V: Into<OsString>>(vars: impl IntoIterator<Item = (K, V)>) -> Self {
        let vars = vars.into_iter().map(|(k, v)| (k.into(), v.into())).collect();
        Self { vars, ssh_config: None, lookup_timeout: Duration::from_secs(30) }
    }

    /// Nothing from any environment: no login, no ssh agent, no proxy. Remotes on this disk still work.
    pub fn isolated() -> Self {
        Self::with_env(Vec::<(OsString, OsString)>::new())
    }

    /// An ssh configuration file read in place of the person's `~/.ssh/config`.
    pub fn with_ssh_config(mut self, path: impl Into<PathBuf>) -> Self {
        self.ssh_config = Some(path.into());
        self
    }

    /// How long the person's git credential helper may take to answer; 30 seconds unless set.
    pub fn with_lookup_timeout(mut self, timeout: Duration) -> Self {
        self.lookup_timeout = timeout;
        self
    }

    fn var(&self, name: &str) -> Option<&OsStr> {
        self.vars.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_os_str())
    }

    /// The proxy an https request to `host` goes through, as curl reads it from the environment: none when
    /// `no_proxy` names the host, one of its parent domains, or `*`.
    pub(crate) fn https_proxy(&self, host: &str) -> Option<String> {
        let last_set = |names: &[&str]| names.iter().rev().find_map(|name| self.var(name)?.to_str());
        let bypass = last_set(&["NO_PROXY", "no_proxy"]).unwrap_or_default();
        let name = match host.rsplit_once(':') {
            Some((name, port))
                if port.bytes().all(|b| b.is_ascii_digit()) && (!name.contains(':') || name.ends_with(']')) =>
            {
                name
            }
            _ => host,
        };
        let name = name.to_ascii_lowercase();
        let bypassed =
            bypass.split(',').map(|entry| entry.trim().trim_start_matches('.').to_ascii_lowercase()).any(|entry| {
                entry == "*" || (!entry.is_empty() && (name == entry || name.ends_with(&format!(".{entry}"))))
            });
        let proxy = last_set(&["HTTPS_PROXY", "https_proxy"]).or_else(|| last_set(&["ALL_PROXY", "all_proxy"]));
        proxy.filter(|proxy| !bypassed && !proxy.is_empty()).map(str::to_string)
    }

    fn vars(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.vars.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }
}

impl std::fmt::Debug for Network {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = self.vars.iter().map(|(k, _)| k.to_string_lossy()).collect();
        f.debug_struct("Network")
            .field("vars", &names)
            .field("ssh_config", &self.ssh_config)
            .field("lookup_timeout", &self.lookup_timeout)
            .finish()
    }
}

/// Where `name` is in `path`, searching absolute directories only: an empty, `.` or relative entry would find a
/// program planted in whatever directory loom-vcs runs in.
pub(crate) fn program_on(path: &OsStr, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
        .find(|candidate| candidate.is_file())
}

/// Variables git, curl and ssh read for a network call, passed on from the person's environment: the home directory
/// (where curl finds `.netrc`), proxies, extra certificate authorities and the ssh agent. git's own settings for them
/// are ignored with the rest of the global configuration.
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
/// nothing, runs no local command, opens its own connection and leaves none behind, and gives up on a dead one. Given
/// before the person's configuration, so these win over it.
const SSH_OPTIONS: &[&str] = &[
    "BatchMode=yes",
    "StrictHostKeyChecking=yes",
    "UpdateHostKeys=no",
    "ForwardAgent=no",
    "ForwardX11=no",
    "ClearAllForwardings=yes",
    "Tunnel=no",
    "PermitLocalCommand=no",
    "ControlMaster=no",
    "ControlPath=none",
    "ConnectTimeout=30",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=4",
];

/// An http transfer slower than 1000 bytes a second for a minute is given up: a stalled remote must not hold the
/// remote's lock for good. A slow one that keeps moving is not cut off.
const HTTP_LIMITS: &[&str] = &["http.lowSpeedLimit=1000", "http.lowSpeedTime=60"];

/// Whether an https login can reach git here without being exposed: through an inherited descriptor, which needs a
/// unix system. Elsewhere https works for repositories that need no login.
const HANDS_OVER_LOGINS: bool = cfg!(unix);

/// The descriptors credential helpers read logins from: the remote's, then the proxy's. git and its transport programs
/// pass them down without knowing of them.
#[cfg(unix)]
const LOGIN_FDS: [i32; 2] = [3, 4];

/// The credential helper for the login on descriptor `fd`. git calls it with `get`, `store` or `erase`; only `get`
/// answers, so nothing is stored and nothing is erased anywhere.
#[cfg(unix)]
fn login_helper(fd: i32) -> String {
    format!("!f() {{ test \"$1\" != get || cat <&{fd}; }}; f")
}

/// What a git command that talks to one remote is given: that remote's transport, and the person's logins for it and
/// for the proxy in between.
pub(crate) struct Access {
    endpoint: Endpoint,
    login: Option<Login>,
    /// The proxy's URL and the password the person keeps for it, when the proxy's URL names only a user.
    proxy_login: Option<(String, Login)>,
    env: Vec<(OsString, OsString)>,
    ssh_command: Option<String>,
}

impl Access {
    /// Looks up the person's login for an HTTPS endpoint; `git_dir` is the store's own repository.
    pub(crate) fn new(network: &Network, git_dir: &Path, endpoint: Endpoint) -> Result<Self> {
        let (mut login, mut proxy_login) = (None, None);
        if let Endpoint::Http { host, path, .. } = &endpoint
            && HANDS_OVER_LOGINS
        {
            let question = Question { protocol: endpoint.protocol(), host, path: Some(path), username: None };
            login = login::find(network, git_dir, &question)?;
            if let Some(proxy) = proxy_user(network, endpoint.protocol()) {
                let question =
                    Question { protocol: &proxy.protocol, host: &proxy.host, path: None, username: Some(&proxy.user) };
                proxy_login = login::find(network, git_dir, &question)?.map(|login| (proxy.url(), login));
            }
        }
        let env = PASSED_ON
            .iter()
            .filter_map(|name| network.var(name).map(|value| (OsString::from(name), value.to_os_string())))
            .collect();
        let ssh_command = matches!(endpoint, Endpoint::Ssh { .. }).then(|| ssh_command(network.ssh_config.as_deref()));
        Ok(Self { endpoint, login, proxy_login, env, ssh_command })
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
            settings.extend(["http.followRedirects=false", "http.sslVerify=true"].map(String::from));
            settings.extend(HTTP_LIMITS.iter().map(|limit| limit.to_string()));
        }
        for setting in settings {
            cmd.arg("-c").arg(setting);
        }
        cmd.env_remove("HOME").envs(self.env.iter().map(|(k, v)| (k, v)));
        #[cfg(unix)]
        if let Endpoint::Http { host, .. } = &self.endpoint {
            let remote = self.login.as_ref().map(|login| (format!("{protocol}://{host}"), login));
            let proxy = self.proxy_login.as_ref().map(|(url, login)| (url.clone(), login));
            hand_over(cmd, remote.into_iter().chain(proxy))?;
        }
        Ok(())
    }

    /// `text` with the login taken out, for a message built from what git or a remote said.
    pub(crate) fn redact(&self, text: &str) -> String {
        let logins = self.login.iter().chain(self.proxy_login.iter().map(|(_, login)| login));
        logins.fold(text.to_string(), |text, login| login.redact(&text))
    }

    /// What to do about a failure git described in `stderr`, when it is about the login or the host's identity.
    pub(crate) fn advice(&self, stderr: &str) -> Option<String> {
        advice::for_failure(&self.endpoint, self.login.is_some(), stderr)
    }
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

/// The proxy git would use for `protocol`, read from the environment in git's own order, when its URL names a user but
/// no password: then git asks credential helpers for the password.
fn proxy_user(network: &Network, protocol: &str) -> Option<url::ProxyUser> {
    // Of each list the last one set wins; an empty one means no proxy.
    let last_set = |names: &[&str]| names.iter().rev().find_map(|name| network.var(name));
    let proxy = match protocol {
        "https" => last_set(&["HTTPS_PROXY", "https_proxy"]),
        _ => last_set(&["http_proxy"]),
    };
    let proxy = proxy.or_else(|| last_set(&["ALL_PROXY", "all_proxy"]))?;
    url::ProxyUser::parse(proxy.to_str()?)
}

/// Gives each login, from a pipe filled before git starts, to a credential helper that git asks only about that
/// login's URL (`<protocol>://<host>[:<port>]`): never about another proxy or host, or one a redirect or a rewrite
/// names.
#[cfg(unix)]
fn hand_over<'a>(cmd: &mut Command, logins: impl Iterator<Item = (String, &'a Login)>) -> Result<()> {
    use std::io::Write as _;
    use std::os::fd::{AsRawFd as _, OwnedFd};
    use std::os::unix::process::CommandExt as _;

    use crate::error::Error;

    let mut pipes: Vec<OwnedFd> = vec![];
    let mut moves = [(-1, -1); LOGIN_FDS.len()];
    // Once, before the scoped helpers: an empty value empties the list of every URL it applies to at that point.
    cmd.arg("-c").arg("credential.helper=");
    for ((url, login), (target, slot)) in logins.zip(LOGIN_FDS.into_iter().zip(moves.iter_mut())) {
        let (reader, mut writer) = std::io::pipe().map_err(Error::io("making a pipe for a login"))?;
        writer.write_all(login.answer().expose()).map_err(Error::io("handing over a login"))?;
        drop(writer);
        let reader = OwnedFd::from(reader);
        *slot = (reader.as_raw_fd(), target);
        pipes.push(reader);
        let helper = login_helper(target);
        cmd.arg("-c").arg(format!("credential.{url}.helper={helper}"));
    }
    if pipes.is_empty() {
        return Ok(());
    }
    let inherit = move || {
        let _owned = &pipes;
        // Every source is copied out of the way first, so placing one cannot overwrite another.
        let mut copies = [-1; LOGIN_FDS.len()];
        for ((source, _), copy) in moves.iter().zip(copies.iter_mut()).filter(|((source, _), _)| *source >= 0) {
            // SAFETY: fcntl is async-signal-safe and only touches descriptors of the child.
            *copy = unsafe { libc::fcntl(*source, libc::F_DUPFD_CLOEXEC, 64) };
            if *copy < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        for ((_, target), copy) in moves.iter().zip(copies).filter(|(_, copy)| *copy >= 0) {
            // SAFETY: dup2 is async-signal-safe; the copy it leaves at `target` is open across exec.
            if unsafe { libc::dup2(copy, *target) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    };
    // SAFETY: the closure allocates nothing and only calls async-signal-safe functions between fork and exec.
    unsafe { cmd.pre_exec(inherit) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(cmd: &Command) -> Vec<String> {
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn an_https_request_takes_the_proxy_curl_would_and_skips_it_where_no_proxy_says() {
        let network = |vars: &[(&str, &str)]| Network::with_env(vars.iter().copied());
        let proxied = network(&[("https_proxy", "http://p:3128"), ("no_proxy", "internal.example, .corp")]);
        assert_eq!(proxied.https_proxy("api.github.com").as_deref(), Some("http://p:3128"));
        for host in ["internal.example", "ghe.internal.example:8443", "git.corp", "GIT.CORP"] {
            assert_eq!(proxied.https_proxy(host), None, "{host}");
        }
        assert_eq!(proxied.https_proxy("notinternal.example"), Some("http://p:3128".to_string()));
        let all = network(&[("ALL_PROXY", "socks5://p:1080")]);
        assert_eq!(all.https_proxy("api.github.com").as_deref(), Some("socks5://p:1080"));
        assert_eq!(network(&[("HTTPS_PROXY", "http://p"), ("NO_PROXY", "*")]).https_proxy("a.b"), None);
        assert_eq!(network(&[]).https_proxy("api.github.com"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_login_reaches_git_in_no_argument_and_no_variable_and_only_for_the_remote_s_own_url() {
        use super::login::Secret;

        let password = "tok-never-in-argv";
        let login = Login::new(b"someone", Secret(password.as_bytes().to_vec()));
        let endpoint = Endpoint::parse("https://git.example.com:8443/o/r.git").unwrap();
        let access =
            Access { endpoint, login: Some(login.unwrap()), proxy_login: None, env: vec![], ssh_command: None };
        let mut cmd = Command::new("git");
        access.configure(&mut cmd).unwrap();
        let args = args(&cmd);
        let helpers: Vec<&String> = args.iter().filter(|a| a.starts_with("credential.")).collect();
        let scoped = format!("credential.https://git.example.com:8443.helper={}", login_helper(3));
        assert_eq!(helpers, [&"credential.helper=".to_string(), &scoped], "a helper any host may ask");
        for setting in ["http.followRedirects=false", "http.sslVerify=true", "http.lowSpeedTime=60"] {
            assert!(args.contains(&setting.to_string()), "{setting}: {args:?}");
        }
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
    fn ssh_never_prompts_trusts_new_host_keys_forwards_or_shares_a_connection() {
        let command = ssh_command(Some(Path::new("/tmp/it's here/config")));
        for option in [
            "BatchMode=yes",
            "StrictHostKeyChecking=yes",
            "UpdateHostKeys=no",
            "ForwardAgent=no",
            "Tunnel=no",
            "ControlMaster=no",
            "ControlPath=none",
            "ServerAliveInterval=15",
        ] {
            assert!(command.contains(&format!("-o {option}")), "{option}: {command}");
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
        let args = args(&cmd);
        assert!(args.contains(&"protocol.allow=never".to_string()), "{args:?}");
        assert!(args.contains(&"protocol.ssh.allow=always".to_string()), "{args:?}");
        assert!(!args.iter().any(|a| a.starts_with("credential.")), "{args:?}");
        let envs: Vec<_> = cmd.get_envs().filter(|(_, v)| v.is_some()).map(|(k, _)| k.to_owned()).collect();
        assert_eq!(envs, vec![OsString::from("SSH_AUTH_SOCK")]);
    }

    #[cfg(unix)]
    #[test]
    fn a_program_is_never_found_through_a_relative_path_entry() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let planted = dir.path().join("planted");
        std::fs::create_dir(&planted).unwrap();
        let program = planted.join("loom-vcs-test-program");
        std::fs::write(&program, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A relative entry that leads from this process's directory to the planted one.
        let cwd = std::env::current_dir().unwrap();
        let up = "../".repeat(cwd.components().count() - 1);
        let relative = format!("{up}{}", planted.display().to_string().trim_start_matches('/'));
        assert!(Path::new(&relative).join("loom-vcs-test-program").is_file(), "{relative}");
        let path = format!(":.:{relative}");
        assert_eq!(program_on(OsStr::new(&path), "loom-vcs-test-program"), None);
        let absolute = format!(":{}", planted.display());
        assert_eq!(program_on(OsStr::new(&absolute), "loom-vcs-test-program"), Some(program));
    }
}
