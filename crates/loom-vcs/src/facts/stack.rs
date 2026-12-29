//! The stack's fields: each change from the copy's down to its base, with its branch and pull request.

use loom_vcs_core::records::BranchState;
use serde::{Serialize, Serializer};

use crate::commands::Context;

#[derive(Debug, Default, Serialize)]
pub struct StackFacts {
    pub stack: Option<Vec<StackEntry>>,
}

#[derive(Debug, Serialize)]
pub struct StackEntry {
    pub change: String,
    /// The ref the stack follows, as `trunk`.
    pub base: String,
    pub branch: Option<String>,
    #[serde(serialize_with = "state_name")]
    pub state: BranchState,
    pub pr: Option<u64>,
    /// The commit last pushed.
    pub sent: Option<String>,
    /// A teammate's head, when they moved the branch away from `sent`.
    pub teammate_head: Option<String>,
}

fn state_name<S: Serializer>(state: &BranchState, out: S) -> Result<S::Ok, S::Error> {
    out.serialize_str(state.name())
}

pub fn collect(_: &Context) -> StackFacts {
    StackFacts::default()
}
