//! What loom-vcs asks of a git host's review API: pull requests by number or head branch, creating and editing them,
//! moving their base, and commenting. Pushing and fetching are git's, through the bridge, and never go through here.
//!
//! Every call fails with a [`Failure`]: `network` when the host could not be reached, `api-login` when it needs a
//! person to log in, and `protected-remote` when it refuses on policy.

pub mod github;

use std::fmt;

use crate::lanes::ids::CommitId;
use crate::rule::{Failure, Next, Rule, closed_list};

closed_list! {
    /// The kinds of host loom-vcs talks to.
    pub enum HostKind {
        GitHub = "github",
        /// Any other git host.
        Generic = "generic",
    }
}

closed_list! {
    /// The hosts with one command that logs a person in for both git and the host's API, by reusing the login the
    /// host's own tool already holds. A step is meant to run, so a host without one gets advice and no step.
    pub enum LoginSetup {
        GitHub = "github",
    }
}

impl LoginSetup {
    pub fn argv(self) -> Vec<String> {
        let argv: &[&str] = match self {
            LoginSetup::GitHub => &["gh", "auth", "setup-git"],
        };
        argv.iter().map(|arg| (*arg).to_owned()).collect()
    }
}

impl HostKind {
    /// The `api-login` refusal for `host`: the login step where one exists, else what to set up.
    pub fn login_needed(self, host: &str) -> Failure {
        match self {
            HostKind::GitHub => Failure::new(
                Rule::ApiLogin,
                format!("{host} needs a login; this gives git the login gh holds, then run the command again"),
            )
            .with_next(Next::HostLogin(LoginSetup::GitHub)),
            HostKind::Generic => Failure::new(
                Rule::ApiLogin,
                format!(
                    "{host} needs a login: set up a git credential helper that holds one (`git help credentials`), \
                     then run the command again"
                ),
            ),
        }
    }
}

/// A pull request's number on its host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrNumber(pub u64);

impl fmt::Display for PrNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrState {
    Open,
    /// Closed without merging.
    Closed,
    /// Merged; the host's merge, squash or rebase result is this commit.
    Merged {
        commit: CommitId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    pub number: PrNumber,
    pub title: String,
    pub body: String,
    /// The branch it proposes.
    pub head: String,
    /// The commit the head branch was at, as the host last saw it: whether what merged was what this store sent, or a
    /// teammate's later push.
    pub head_commit: CommitId,
    /// The branch it would merge into.
    pub base: String,
    pub draft: bool,
    pub state: PrState,
    /// Where a person opens it.
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewPull {
    pub title: String,
    pub body: String,
    pub head: String,
    pub base: String,
    pub draft: bool,
}

/// Fields to change on a pull request; `None` leaves one as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullEdit {
    pub title: Option<String>,
    pub body: Option<String>,
    pub draft: Option<bool>,
}

pub trait Host {
    fn pull(&self, number: PrNumber) -> Result<PullRequest, Failure>;
    /// Every pull request, open or not, whose head is this branch, newest first.
    fn pulls_from(&self, head: &str) -> Result<Vec<PullRequest>, Failure>;
    fn create(&self, pull: &NewPull) -> Result<PullRequest, Failure>;
    fn edit(&self, number: PrNumber, edit: &PullEdit) -> Result<PullRequest, Failure>;
    /// Points the pull request at another base branch, as after the change below it lands.
    fn retarget(&self, number: PrNumber, base: &str) -> Result<PullRequest, Failure>;
    fn comment(&self, number: PrNumber, body: &str) -> Result<(), Failure>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_host_whose_tool_logs_in_gets_a_step_and_any_other_gets_advice() {
        let github = HostKind::GitHub.login_needed("github.com");
        assert_eq!(github.rule, Rule::ApiLogin);
        assert_eq!(github.next, [Next::HostLogin(LoginSetup::GitHub)]);
        assert_eq!(github.next[0].argv(), ["gh", "auth", "setup-git"]);

        let other = HostKind::Generic.login_needed("git.example.com");
        assert_eq!(other.rule, Rule::ApiLogin);
        assert!(other.next.is_empty(), "a step is meant to run, and no one command logs in to any host");
        assert!(other.message.contains("git.example.com") && other.message.contains("credential helper"));
    }
}
