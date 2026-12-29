//! The time a command runs at.

use std::time::{Duration, SystemTime};

use loom_vcs_core::rule::{Failure, Rule};

/// Now. A test build takes `LOOM_VCS_NOW`, seconds since the epoch, so tests never read the wall clock; any other
/// build ignores it, so no environment can move a person's clock.
pub fn now() -> Result<SystemTime, Failure> {
    let Some(secs) = std::env::var_os("LOOM_VCS_NOW").filter(|_| cfg!(feature = "test-clock")) else {
        return Ok(SystemTime::now());
    };
    let secs = secs
        .to_str()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Failure::new(Rule::Usage, "LOOM_VCS_NOW is not whole seconds since the epoch"))?;
    Ok(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
}
