//! The change's fields: which change, its conflicts, backups, and paths a stale write reverted.

use loom_vcs_core::closed_list;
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
    #[serde(serialize_with = "by_name")]
    pub kind: ConflictKind,
}

closed_list! {
    /// What a change conflicts in: a file's content, its description, or which change it sits on.
    pub enum ConflictKind {
        File = "file",
        Description = "description",
        Parent = "parent",
    }
}

#[derive(Debug, Serialize)]
pub struct Backup {
    pub id: String,
    #[serde(serialize_with = "by_name")]
    pub why: BackupWhy,
}

closed_list! {
    /// Why a tree was kept as a backup. The command line owns these names, so the history engine can change how it
    /// tells them apart without changing what a reader sees.
    pub enum BackupWhy {
        /// An entry loom-vcs did not make, found in the copy's area.
        Foreign = "foreign",
        /// Ignored files of a folder a prune freed.
        Ignored = "ignored",
        /// A save whose change has no visible commit.
        ChangeGone = "change-gone",
        /// What was written into a build that was never published.
        NeverPublished = "never-published",
        /// A commit already on trunk that a merge of operations rewrote; the original is kept.
        RewrittenImmutable = "rewritten-immutable",
        /// The copy's edits, kept when a change that is not ours has two visible commits, so neither is built on.
        ForeignDivergent = "foreign-divergent",
    }
}

pub fn collect(_: &Context) -> ChangeFacts {
    ChangeFacts::default()
}

/// A closed list's value as its name.
fn by_name<T: Copy + Into<&'static str>, S: Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str((*value).into())
}
