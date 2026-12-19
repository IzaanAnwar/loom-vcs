//! The processes seen holding a generation. Seeing one keeps the generation and is reported; seeing none proves
//! nothing, since another user's processes and descriptors in flight cannot be listed.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::path::PathBuf;

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;
use crate::lanes::backend::Holders;

/// Processes of this user whose current directory, descriptors or mappings lie under `root`. The root is compared
/// after resolving its links, as the kernel reports paths.
pub fn holders_of(root: PathBuf) -> Holders {
    let root = std::fs::canonicalize(&root).unwrap_or(root);
    let (seen, complete) = platform::scan(&[root]);
    Holders { seen, complete }
}
