//! Kill points for crash tests. With the `test-fault` feature, a process whose `LOOM_VCS_KILL_AT` names a point
//! aborts there, as a power cut or `kill -9` would stop it. Without the feature every point compiles to nothing.

/// What a killed process prints just before it aborts, followed by the point's name, so a test can tell a kill at
/// the named point from any other way of dying.
pub const KILLED_AT: &str = "loom-vcs: killed at ";

/// Stops the process at once when this point is the one named for the crash test.
#[inline]
pub fn kill_point(name: &str) {
    #[cfg(feature = "test-fault")]
    if std::env::var("LOOM_VCS_KILL_AT").is_ok_and(|at| at == name) {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "{KILLED_AT}{name}");
        std::process::abort();
    }
    #[cfg(not(feature = "test-fault"))]
    let _ = name;
}

#[cfg(feature = "test-fault")]
thread_local! {
    static GIT_CALLS: std::cell::RefCell<Option<Vec<String>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` and returns, with its result, every `git` invocation it made on this thread (the repository and the
/// arguments, each as one line), so a test can prove what git ran on.
#[cfg(feature = "test-fault")]
pub fn record_git_calls<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
    GIT_CALLS.with(|c| *c.borrow_mut() = Some(vec![]));
    let out = f();
    let calls = GIT_CALLS.with(|c| c.borrow_mut().take()).unwrap_or_default();
    (out, calls)
}

/// Notes one `git` invocation for `record_git_calls`.
#[inline]
pub(crate) fn note_git_call(call: impl FnOnce() -> String) {
    #[cfg(feature = "test-fault")]
    GIT_CALLS.with(|c| {
        if let Some(calls) = c.borrow_mut().as_mut() {
            calls.push(call());
        }
    });
    #[cfg(not(feature = "test-fault"))]
    let _ = call;
}
