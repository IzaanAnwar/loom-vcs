//! What loom-vcs asks of a git host's review API: pull requests by number or head branch, creating and editing them,
//! moving their base, and commenting. Pushing and fetching are git's, through the bridge, and never go through here.
//!
//! Every call fails with a [`Failure`]: `network` when the host could not be reached, `api-login` when it needs a
//! person to log in, and `protected-remote` when it refuses on policy.

pub mod github;

use std::fmt;

use crate::lanes::ids::CommitId;
use crate::rule::{Failure, closed_list};

closed_list! {
    /// The kinds of host whose login loom-vcs can tell a person how to set up. git uses the same login for pushes,
    /// so setting it up once serves both.
    pub enum HostKind {
        GitHub = "github",
        /// Any other git host: git's own credential helper for this platform.
        Generic = "generic",
    }
}

impl HostKind {
    /// The command that sets up the person's login for git and the host's API.
    pub fn login_setup(self) -> Vec<String> {
        let argv: &[&str] = match self {
            HostKind::GitHub => &["gh", "auth", "setup-git"],
            HostKind::Generic => &["git", "config", "--global", "credential.helper", CREDENTIAL_HELPER],
        };
        argv.iter().map(|arg| (*arg).to_owned()).collect()
    }
}

/// The helper that keeps a login in the platform's own secret store, where there is one; elsewhere, in memory only,
/// never in a plain file.
const CREDENTIAL_HELPER: &str = if cfg!(target_os = "macos") {
    "osxkeychain"
} else if cfg!(windows) {
    "manager"
} else {
    "cache"
};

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
