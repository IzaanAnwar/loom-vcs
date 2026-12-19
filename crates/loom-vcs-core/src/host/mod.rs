//! What loom-vcs asks of a git host's review API: pull requests by number or head branch, creating and editing them,
//! moving their base, and commenting. Pushing and fetching are git's, through the bridge, and never go through here.
//!
//! Every call fails with a [`Failure`]: `network` when the host could not be reached, `api-login` when it needs a
//! person to log in, and `protected-remote` when it refuses on policy.

pub mod github;

use std::fmt;

use crate::rule::Failure;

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
    /// Merged; the host's merge, squash or rebase result is this commit, as hex.
    Merged {
        commit: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequest {
    pub number: PrNumber,
    pub title: String,
    pub body: String,
    /// The branch it proposes.
    pub head: String,
    /// The branch it would merge into.
    pub base: String,
    pub draft: bool,
    pub state: PrState,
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
