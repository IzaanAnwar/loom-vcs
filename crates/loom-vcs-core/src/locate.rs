//! Which store and copy a command runs in, found from its directory.

use std::path::{Path, PathBuf};

use crate::lanes::ids::{CopyId, GenId};
use crate::rule::Failure;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located {
    pub store: PathBuf,
    /// The copy itself. Its name can pass to a newer copy once this one closes, so act on the id.
    pub id: CopyId,
    /// The copy's name, for people.
    pub copy: String,
    /// The copy's live folder: where a command from an older folder should run instead.
    pub folder: PathBuf,
    /// Set when the directory is an older folder of the copy, retired by an update; names that folder's generation.
    pub retired: Option<GenId>,
}

pub trait Locate {
    /// The copy `dir` is in, or with `copy`, that copy of `dir`'s store. `None` when `dir` is in no store.
    fn locate(&self, dir: &Path, copy: Option<&str>) -> Result<Option<Located>, Failure>;
}
