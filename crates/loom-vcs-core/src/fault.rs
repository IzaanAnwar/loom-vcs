//! Kill points for crash tests. With the `test-fault` feature, a process whose `LOOM_VCS_KILL_AT` names a point
//! aborts there, as a power cut or `kill -9` would stop it. Without the feature every point compiles to nothing.

/// Stops the process at once when this point is the one named for the crash test.
#[inline]
pub fn kill_point(name: &str) {
    #[cfg(feature = "test-fault")]
    if std::env::var("LOOM_VCS_KILL_AT").is_ok_and(|at| at == name) {
        std::process::abort();
    }
    #[cfg(not(feature = "test-fault"))]
    let _ = name;
}
