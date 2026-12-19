//! What to tell the person when git fails on a login or a host's identity: what happened and the command to run.
//! Host-neutral, except where a host has its own login command.

use super::Endpoint;

/// Advice for a failure git described in `stderr`, or `None` when it is not about a login or a host key. `had_login`
/// says whether git was given the person's login.
pub(crate) fn for_failure(endpoint: &Endpoint, had_login: bool, stderr: &str) -> Option<String> {
    match endpoint {
        Endpoint::Local(_) => None,
        Endpoint::Http { host, .. } => http(host, had_login, stderr),
        Endpoint::Ssh { user, host } => ssh(user.as_deref(), host, stderr),
    }
}

fn http(host: &str, had_login: bool, stderr: &str) -> Option<String> {
    let says = |marks: &[&str]| marks.iter().any(|mark| stderr.contains(mark));
    if says(&["returned error: 301", "returned error: 302", "returned error: 307", "returned error: 308"]) {
        return Some(format!(
            "{host} sent the request to another address. loom-vcs does not follow redirects with a login: use the URL \
             the host shows for cloning (some hosts need the `.git` at the end)"
        ));
    }
    let refused = says(&["Authentication failed", "returned error: 401", "could not read Username"]);
    let forbidden = says(&["returned error: 403", "Permission to", "denied to", "not authorized", "Forbidden"]);
    let missing = says(&["Repository not found", "returned error: 404"]);
    match had_login {
        false if !super::HANDS_OVER_LOGINS && (refused || forbidden || missing) => Some(format!(
            "{host} asked for a login, and loom-vcs cannot yet hand an https login to git on this system. Use the \
             repository's SSH URL"
        )),
        false if refused || forbidden => Some(format!(
            "{host} asked for a login, and your git credential helper keeps none for it. {}, or use the repository's \
             SSH URL",
            log_in(host, Case::Sentence)
        )),
        false if missing => Some(format!(
            "{host} shows no repository at this URL without a login. Check the URL; if the repository is private, {}",
            log_in(host, Case::Clause)
        )),
        true if refused => Some(format!(
            "{host} refused the login from your git credential helper; it may have expired or been revoked. {} \
             again. loom-vcs never changes a saved login",
            log_in(host, Case::Sentence)
        )),
        true if forbidden || missing => Some(format!(
            "the login from your git credential helper cannot reach this repository on {host}: it does not exist, or \
             the login lacks access to it. Check the URL, and that the login may read and write the repository"
        )),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum Case {
    Sentence,
    Clause,
}

/// How the person signs in to `host`, by the host's own tools where it has them.
fn log_in(host: &str, case: Case) -> String {
    let command = match host {
        "github.com" => Some("gh auth setup-git"),
        "gitlab.com" => Some("glab auth login"),
        _ => None,
    };
    let general = "store a login with your git credential helper";
    let text = match command {
        Some(command) => format!("run `{command}`, or {general}"),
        None => general.to_string(),
    };
    match case {
        Case::Clause => text,
        Case::Sentence => {
            let mut chars = text.chars();
            chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
        }
    }
}

fn ssh(user: Option<&str>, host: &str, stderr: &str) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_login_is_met_with_what_works_on_this_system() {
        let github = for_failure(&Endpoint::parse("https://github.com/o/r.git").unwrap(), false, "returned error: 401");
        let want = if super::super::HANDS_OVER_LOGINS {
            "github.com asked for a login, and your git credential helper keeps none for it. Run `gh auth setup-git`, \
             or store a login with your git credential helper, or use the repository's SSH URL"
        } else {
            "github.com asked for a login, and loom-vcs cannot yet hand an https login to git on this system. Use the \
             repository's SSH URL"
        };
        assert_eq!(github.as_deref(), Some(want));
    }

    #[test]
    fn a_host_s_own_login_command_is_named_and_others_stay_general() {
        assert!(log_in("github.com", Case::Sentence).starts_with("Run `gh auth setup-git`"));
        assert!(log_in("gitlab.com", Case::Sentence).starts_with("Run `glab auth login`"));
        assert_eq!(log_in("git.example.com", Case::Sentence), "Store a login with your git credential helper");
        assert_eq!(log_in("git.example.com", Case::Clause), "store a login with your git credential helper");
    }

    #[test]
    fn only_a_redirect_status_is_taken_for_a_redirect() {
        let endpoint = Endpoint::parse("https://gitlab.com/o/r").unwrap();
        let moved = for_failure(&endpoint, false, "fatal: ... The requested URL returned error: 301").unwrap();
        assert!(moved.contains("`.git`"), "{moved}");
        assert!(for_failure(&endpoint, false, "warning: redirecting to https://gitlab.com/o/r.git/").is_none());
    }

    #[test]
    fn ssh_failures_say_what_to_run() {
        let unknown = ssh(Some("git"), "bitbucket.org", "Host key verification failed.").unwrap();
        assert!(unknown.contains("ssh -T git@bitbucket.org"), "{unknown}");
        let refused = ssh(None, "h", "git@h: Permission denied (publickey).").unwrap();
        assert!(refused.contains("ssh-add"), "{refused}");
        assert!(ssh(None, "h", "fatal: unable to write: Permission denied").is_none());
        assert!(ssh(None, "h", "Connection refused").is_none());
    }
}
