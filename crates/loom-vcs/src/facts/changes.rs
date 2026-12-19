//! The change's fields: which change, its conflicts, backups, and paths a stale write reverted.

use loom_vcs_core::lanes::engine::Why;
use serde::{Serialize, Serializer};

use crate::commands::Context;

#[derive(Debug, Default, Serialize)]
pub struct ChangeFacts {
    pub change: Option<String>,
    /// Every conflict in the copy's stack, so a reader sees which change holds each one without asking again.
    pub conflicts: Option<Vec<Conflict>>,
    /// Backups waiting to be applied, each with why no change could take it.
    pub backups: Option<Vec<Backup>>,
    /// Paths the first save after an update found closer to their old version.
    pub reverted_by_stale_write: Option<Vec<String>>,
}

#[derive(Debug, Serialize)]
pub struct Conflict {
    pub change: String,
    /// The conflicted path, for a `file` conflict only.
    pub path: Option<String>,
    pub kind: ConflictKind,
}

/// What a change conflicts in: a file's content, its description, or which change it sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictKind {
    File,
    Description,
    Parent,
}

impl ConflictKind {
    pub const ALL: [Self; 3] = [Self::File, Self::Description, Self::Parent];
}

#[derive(Debug, Serialize)]
pub struct Backup {
    pub id: String,
    #[serde(serialize_with = "serialize_why")]
    pub why: Why,
}

/// Every reason a tree is kept as a backup, as `why` names it.
pub const BACKUP_WHYS: [Why; 5] =
    [Why::Foreign, Why::Ignored, Why::ChangeGone, Why::ChangeDivergent, Why::NeverPublished];

pub fn why_name(why: Why) -> &'static str {
    match why {
        Why::Foreign => "foreign",
        Why::Ignored => "ignored",
        Why::ChangeGone => "change-gone",
        Why::ChangeDivergent => "change-divergent",
        Why::NeverPublished => "never-published",
    }
}

fn serialize_why<S: Serializer>(why: &Why, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(why_name(*why))
}

pub fn collect(_: &Context) -> ChangeFacts {
    ChangeFacts::default()
}
