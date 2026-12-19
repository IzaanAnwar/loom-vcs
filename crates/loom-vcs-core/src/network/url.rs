//! What a remote's URL names: a repository on this disk, or a host reached over HTTPS or SSH.
//!
//! Anything else is refused before git sees it: plain HTTP to another machine and `git://` carry code and logins
//! unencrypted, and `<helper>::<address>` runs a program named in the URL.

use std::path::PathBuf;

/// Where a remote is, as far as loom-vcs reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    /// A repository on this disk.
    Local(PathBuf),
    /// A host reached with git's smart HTTP protocol. `tls` is false only for this machine.
    Http { tls: bool, host: String, path: String },
    /// A host reached with `ssh`. `user` is the login the URL names, if any.
    Ssh { user: Option<String>, host: String },
}

impl Endpoint {
    /// Reads a remote URL. The error says why it is refused and never repeats the URL, which may be a secret.
    pub(crate) fn parse(url: &str) -> Result<Self, String> {
        if carries_credentials(url) {
            return Err("its URL carries credentials, or a query or fragment that may hold some. git would show them \
                        to every process; take them out of it"
                .into());
        }
        if url.chars().any(char::is_control) {
            return Err("its URL holds a control character".into());
        }
        if let Some((helper, _)) = url.split_once("::")
            && !helper.is_empty()
            && helper.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
        {
            return Err(format!("its URL names the git remote helper {helper:?}, which runs a program; {REACHABLE}"));
        }
        if let Some(path) = local_path(url) {
            return Ok(Self::Local(path));
        }
        let Some((scheme, rest)) = url.split_once("://") else {
            return scp_like(url);
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        match scheme.to_ascii_lowercase().as_str() {
            "https" => Ok(Self::Http { tls: true, host: host(authority)?, path: path.to_string() }),
            "http" => {
                let host = host(authority)?;
                if !is_loopback(&host) {
                    return Err(
                        "its URL uses http://, which sends logins and code unencrypted; use its https:// URL".into()
                    );
                }
                Ok(Self::Http { tls: false, host, path: path.to_string() })
            }
            "ssh" | "git+ssh" | "ssh+git" => {
                let (user, host_port) = split_user(authority)?;
                Ok(Self::Ssh { user, host: name_of(&host(host_port)?).to_string() })
            }
            "git" => {
                Err("its URL uses git://, which is unencrypted and unauthenticated; use its https:// or ssh URL".into())
            }
            _ => Err(format!("its URL uses {scheme}://; {REACHABLE}")),
        }
    }

    /// The name git gives this transport in `protocol.<name>.allow`.
    pub(crate) fn protocol(&self) -> &'static str {
        match self {
            Self::Local(_) => "file",
            Self::Http { tls: true, .. } => "https",
            Self::Http { tls: false, .. } => "http",
            Self::Ssh { .. } => "ssh",
        }
    }
}

const REACHABLE: &str = "loom-vcs reaches remotes over https://, ssh, or a path on this disk";

/// `[user@]host:path`, git's short form of an SSH URL.
fn scp_like(url: &str) -> Result<Endpoint, String> {
    let (authority, _) = url.split_once(':').ok_or_else(|| format!("its URL is not one git reads; {REACHABLE}"))?;
    let (user, host_name) = split_user(authority)?;
    Ok(Endpoint::Ssh { user, host: host(host_name)? })
}

fn split_user(authority: &str) -> Result<(Option<String>, &str), String> {
    let Some((user, host)) = authority.rsplit_once('@') else {
        return Ok((None, authority));
    };
    let valid = !user.is_empty()
        && !user.starts_with('-')
        && user.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
    if valid { Ok((Some(user.to_string()), host)) } else { Err("its URL names a user ssh would misread".into()) }
}

/// A host name, with its port if it has one. One that ssh or a credential helper could read as something else is
/// refused.
fn host(authority: &str) -> Result<String, String> {
    let valid = !authority.is_empty()
        && !authority.starts_with('-')
        && authority.chars().all(|c| c.is_ascii_alphanumeric() || ".-_:[]".contains(c));
    if valid { Ok(authority.to_string()) } else { Err("its URL does not name a host loom-vcs can reach".into()) }
}

/// A host without its port. An IPv6 address keeps its brackets.
fn name_of(host: &str) -> &str {
    match host.rsplit_once(':') {
        Some((name, port))
            if port.chars().all(|c| c.is_ascii_digit()) && (!name.contains(':') || name.ends_with(']')) =>
        {
            name
        }
        _ => host,
    }
}

fn is_loopback(host: &str) -> bool {
    matches!(name_of(host), "127.0.0.1" | "localhost" | "[::1]")
}

/// Whether a URL may hold what only its owner may know: a login other than a plain user name of ssh, a query or a
/// fragment.
fn carries_credentials(url: &str) -> bool {
    let (scheme, rest) = url.split_once("://").unwrap_or(("ssh", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let login = authority.rsplit_once('@').map(|(login, _)| login);
    login.is_some_and(|login| !scheme.contains("ssh") || login.contains(':'))
        || (local_path(url).is_none() && rest.contains(['?', '#']))
}

/// The path of a remote on this disk, or `None` for a network URL (`scheme://...` or scp-like `host:path`).
fn local_path(url: &str) -> Option<PathBuf> {
    if let Some(rest) = url.strip_prefix("file://") {
        // As git reads it: a plain path is taken as it is, a URL is not.
        return Some(PathBuf::from(percent_decoded(rest)));
    }
    if url.contains("://") {
        return None;
    }
    // A colon before any slash is git's `host:path` form; a single letter before it is a Windows drive.
    if let Some(colon) = url.find(':')
        && colon > 1
        && !url[..colon].contains('/')
    {
        return None;
    }
    Some(PathBuf::from(url))
}

fn percent_decoded(text: &str) -> String {
    let hex = |at: usize| text.get(at..at + 2).and_then(|two| u8::from_str_radix(two, 16).ok());
    let (mut out, mut at) = (vec![], 0);
    while let Some(byte) = text.as_bytes().get(at) {
        let code = if *byte == b'%' { hex(at + 1) } else { None };
        out.push(code.unwrap_or(*byte));
        at += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A proxy whose URL names a user but no password: git asks credential helpers for the password, at the proxy's own
/// URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProxyUser {
    pub(crate) protocol: String,
    pub(crate) host: String,
    pub(crate) user: String,
}

impl ProxyUser {
    /// Reads a proxy URL as git does (`http://` when it names no scheme). `None` when it names no user, already has a
    /// password, or is not one git and a credential helper would read the same way.
    pub(crate) fn parse(url: &str) -> Option<Self> {
        let (protocol, rest) = url.split_once("://").unwrap_or(("http", url));
        let authority = rest.split(['/', '?', '#']).next()?;
        let (user, host_port) = authority.rsplit_once('@')?;
        let user = percent_decoded(user);
        let valid = |text: &str| !text.is_empty() && !text.chars().any(char::is_control);
        let protocol_ok = protocol.chars().all(|c| c.is_ascii_alphanumeric());
        if user.contains(':') || !valid(&user) || !protocol_ok || protocol.is_empty() {
            return None;
        }
        Some(Self { protocol: protocol.to_ascii_lowercase(), host: host(host_port).ok()?, user })
    }

    /// The URL git matches a credential helper against for this proxy.
    pub(crate) fn url(&self) -> String {
        format!("{}://{}", self.protocol, self.host)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn http(tls: bool, host: &str, path: &str) -> Endpoint {
        Endpoint::Http { tls, host: host.into(), path: path.into() }
    }

    fn ssh(user: Option<&str>, host: &str) -> Endpoint {
        Endpoint::Ssh { user: user.map(String::from), host: host.into() }
    }

    #[test]
    fn hosts_of_every_kind_are_reached_over_https_and_ssh() {
        for (url, want) in [
            ("https://github.com/o/r.git", http(true, "github.com", "o/r.git")),
            ("https://gitlab.com/group/sub/r.git", http(true, "gitlab.com", "group/sub/r.git")),
            ("https://dev.azure.com/org/p/_git/r", http(true, "dev.azure.com", "org/p/_git/r")),
            ("https://git.example.com:8443/r.git", http(true, "git.example.com:8443", "r.git")),
            ("HTTPS://bitbucket.org/o/r.git", http(true, "bitbucket.org", "o/r.git")),
            ("http://127.0.0.1:8080/o/r.git", http(false, "127.0.0.1:8080", "o/r.git")),
            ("http://localhost/r.git", http(false, "localhost", "r.git")),
            ("http://[::1]:9/r.git", http(false, "[::1]:9", "r.git")),
            ("git@github.com:o/r.git", ssh(Some("git"), "github.com")),
            ("gitea.example.com:o/r.git", ssh(None, "gitea.example.com")),
            ("ssh://git@gitlab.com/o/r.git", ssh(Some("git"), "gitlab.com")),
            ("ssh://git@git.example.com:2222/o/r.git", ssh(Some("git"), "git.example.com")),
            ("git+ssh://ssh.dev.azure.com/v3/org/p/r", ssh(None, "ssh.dev.azure.com")),
            ("ssh://git@[::1]:2222/r.git", ssh(Some("git"), "[::1]")),
        ] {
            assert_eq!(Endpoint::parse(url), Ok(want), "{url}");
        }
    }

    #[test]
    fn urls_that_leak_or_run_programs_are_refused_without_repeating_them() {
        for (url, why) in [
            ("http://git.example.com/r.git", "unencrypted"),
            ("http://127.0.0.1.example.com/r.git", "unencrypted"),
            ("git://git.example.com/r.git", "git://"),
            ("ftp://git.example.com/r.git", "ftp://"),
            ("ext::sh -c touch% /tmp/owned", "remote helper"),
            ("fd::3", "remote helper"),
            ("ssh://-oProxyCommand=touch/r.git", "host"),
            ("-oProxyCommand=x:r.git", "host"),
            ("ssh://-x@host/r.git", "user"),
            ("https://host\nwith/r.git", "control"),
            ("https://ho st/r.git", "host"),
        ] {
            let refused = Endpoint::parse(url).unwrap_err();
            assert!(refused.contains(why), "{url}: {refused}");
            assert!(!refused.contains(url), "{refused}");
        }
    }

    #[test]
    fn a_proxy_naming_a_user_without_a_password_is_read_as_git_reads_it() {
        let alice = |protocol: &str, host: &str| ProxyUser {
            protocol: protocol.into(),
            host: host.into(),
            user: "alice".into(),
        };
        assert_eq!(ProxyUser::parse("http://alice@proxy.example:3128"), Some(alice("http", "proxy.example:3128")));
        assert_eq!(ProxyUser::parse("alice@proxy.example:3128/"), Some(alice("http", "proxy.example:3128")));
        assert_eq!(ProxyUser::parse("HTTPS://alice@p:1"), Some(alice("https", "p:1")));
        assert_eq!(ProxyUser::parse("http://al%69ce@p:1").map(|p| p.user), Some("alice".into()));
        assert_eq!(ProxyUser::parse("http://alice@p:1").unwrap().url(), "http://p:1");
        for none in ["http://proxy:3128", "http://alice:pw@proxy:3128", "http://@proxy:1", "http://alice@-x:1", ""] {
            assert_eq!(ProxyUser::parse(none), None, "{none}");
        }
    }

    #[test]
    fn local_paths_are_told_from_network_urls() {
        for local in ["/srv/remote.git", "relative/remote.git", "file:///srv/remote.git", "C:/remote.git"] {
            assert!(local_path(local).is_some(), "{local}");
            assert_eq!(Endpoint::parse(local).unwrap().protocol(), "file", "{local}");
        }
        for network in ["https://example.com/r.git", "ssh://host/r.git", "git@example.com:org/r.git", "host:r.git"] {
            assert!(local_path(network).is_none(), "{network}");
        }
        assert_eq!(local_path("file:///srv/team%20repo%zz%").unwrap(), Path::new("/srv/team repo%zz%"));
        assert_eq!(local_path("/srv/team%20repo").unwrap(), Path::new("/srv/team%20repo"));
    }

    #[test]
    fn a_url_with_a_secret_in_it_is_told_from_one_without() {
        for secret in [
            "https://token@example.com/r.git",
            "https://user:token@example.com/r.git",
            "http://user:@example.com/r.git",
            "ssh://user:word@example.com/r.git",
            "user:word@example.com:r.git",
            "https://example.com/r.git?token=x",
            "https://example.com/r.git#token=x",
            "ssh://git@example.com/r.git?token=x",
            "ssh://git@example.com/r.git#x",
            "git@example.com:org/r.git?token=x",
        ] {
            assert!(carries_credentials(secret), "{secret}");
            assert!(Endpoint::parse(secret).unwrap_err().contains("credentials"), "{secret}");
        }
        for plain in [
            "https://example.com/r.git",
            "https://example.com/@scope/r.git",
            "ssh://git@example.com/r.git",
            "git@example.com:org/r.git",
            "/srv/a@b/r.git",
            "/srv/a?b#c/r.git",
            "file:///srv/a@b/r.git",
        ] {
            assert!(!carries_credentials(plain), "{plain}");
        }
    }
}
