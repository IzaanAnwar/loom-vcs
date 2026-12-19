//! Which store and copy a command runs in, found from its directory.

use std::path::{Path, PathBuf};

use crate::lanes::ids::GenId;
use crate::rule::Failure;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located {
    pub store: PathBuf,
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
