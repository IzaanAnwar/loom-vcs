//! [`Push`] through the store's own leased push.

use super::{Protected, Push};
use crate::Error;
use crate::engine::{Provenance, Repo, Rev};
use crate::lanes::ids::{CommitId, hex};
use crate::rule::{Failure, Next, Rule};

/// Pushes with [`Repo::push`], which keeps every head someone else put on a branch: it replaces a head only while it is
/// the one this store last sent, or when the new commit contains it.
pub struct EnginePush<'a> {
    pub repo: &'a Repo,
    pub remote: &'a str,
    pub url: &'a str,
    pub protected: &'a Protected,
    pub provenance: &'a Provenance,
}

impl Push for EnginePush<'_> {
    fn push(&self, branch: &str, commit: &CommitId) -> Result<(), Failure> {
        let commit = hex(commit.as_bytes());
        let protected = self.protected.names();
        self.repo
            .push(self.remote, self.url, branch, &Rev::Commit(&commit), &protected, self.provenance)
            .map(drop)
            .map_err(|error| refused(branch, error))
    }
}

/// The rule for a push the store refused or could not finish. The store words its refusals for people; the phrases
/// read here are the ones its lease checks write, and a test holds them to it.
fn refused(branch: &str, error: Error) -> Failure {
    match error {
        Error::Refused(why) if ["someone else", "during the push", "does not have"].iter().any(|p| why.contains(p)) => {
            Failure::new(Rule::Lease, format!("{branch} moved on the remote since this store last sent it: {why}"))
                .with_next(Next::loom_vcs(&["sync"]))
        }
        Error::Refused(why) if why.contains("is protected") => Failure::new(Rule::Protected, why),
        Error::Refused(why) if why.contains("conflicted") => {
            Failure::new(Rule::Conflict, why).with_next(Next::loom_vcs(&["resolve", "--list"]))
        }
        Error::Refused(why) => Failure::new(Rule::ProtectedRemote, why),
        Error::Unavailable(why) => Failure::new(Rule::Network, why),
        Error::Engine { context, message } => Failure::new(Rule::Network, format!("{context}: {message}")),
        error @ (Error::Io { .. } | Error::NotFound(_)) => Failure::new(Rule::Bug, error.to_string()),
    }
}
