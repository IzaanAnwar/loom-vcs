//! The copy's fields: its name, what it is behind, and who still holds its older folders.

use std::path::Path;

use loom_vcs_core::locate::{Locate, Located};
use loom_vcs_core::rule::{Failure, Rule};
use serde::Serialize;

use crate::commands::Context;

#[derive(Debug, Default, Serialize)]
pub struct CopyFacts {
    pub copy: Option<String>,
    pub behind: Option<Behind>,
    pub cwd_stale: Option<bool>,
    pub swapped_mid_call: Option<bool>,
    pub holders: Option<Vec<Holder>>,
}

#[derive(Debug, Serialize)]
pub struct Behind {
    pub files: u64,
    pub trunk: u64,
}

/// A process whose working directory or open files are in an older folder of the copy.
#[derive(Debug, Serialize)]
pub struct Holder {
    pub pid: u32,
    pub command: String,
    pub folder: String,
}

pub fn collect(ctx: &Context) -> CopyFacts {
    CopyFacts { copy: ctx.located.as_ref().map(|located| located.copy.clone()), ..CopyFacts::default() }
}

/// How this build finds copies: with no registry of copies yet, no folder is in one.
pub fn locator() -> Box<dyn Locate> {
    Box::new(NoCopies)
}

struct NoCopies;

impl Locate for NoCopies {
    fn locate(&self, _: &Path, copy: Option<&str>) -> Result<Option<Located>, Failure> {
        match copy {
            None => Ok(None),
            Some(name) => Err(Failure::new(Rule::Usage, format!("there is no copy named `{name}`"))),
        }
    }
}
