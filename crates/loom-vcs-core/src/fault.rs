//! Kill points and the flush journal for crash tests. With the `test-fault` feature, a process whose
//! `LOOM_VCS_KILL_AT` names a point aborts there, as a power cut or `kill -9` would stop it; one whose
//! `LOOM_VCS_PAUSE_AT` names it waits there for a line on its standard input, so a test decides what another process
//! does in between; and every flush the store makes is appended to the file `LOOM_VCS_FLUSH_LOG` names, so a test can
//! drop whatever a power cut would lose. Without the feature every point and journal entry compiles to nothing.

/// What a killed process prints just before it aborts, followed by the point's name, so a test can tell a kill at
/// the named point from any other way of dying.
pub const KILLED_AT: &str = "loom-vcs: killed at ";
/// What a process prints when it starts waiting at a point, followed by the point's name.
pub const PAUSED_AT: &str = "loom-vcs: paused at ";

/// Holds, then stops, the process when this point is the one named for the crash test. It holds only the first time.
#[inline]
pub fn kill_point(name: &str) {
    #[cfg(feature = "test-fault")]
    if std::env::var("LOOM_VCS_PAUSE_AT").is_ok_and(|at| at == name) {
        static PAUSED: std::sync::Once = std::sync::Once::new();
        PAUSED.call_once(|| {
            eprintln!("{PAUSED_AT}{name}");
            let _ = std::io::stdin().read_line(&mut String::new());
        });
    }
    #[cfg(feature = "test-fault")]
    if let Ok(at) = std::env::var("LOOM_VCS_KILL_AT") {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static PASSED: AtomicUsize = AtomicUsize::new(0);
        // `name#3` is the third time the process gets there.
        let (point, nth) = at.split_once('#').map_or((at.as_str(), 1), |(p, n)| (p, n.parse().expect("a number")));
        if point == name && PASSED.fetch_add(1, Ordering::Relaxed) + 1 == nth {
            let _ = writeln!(std::io::stderr(), "{KILLED_AT}{at}");
            std::process::abort();
        }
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

/// What a flush made durable, for the power-cut model of crash tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flushed {
    /// A file's contents reached the device's queue.
    File,
    /// A directory's entries reached the device's queue.
    Dir,
    /// Everything queued before this point is on stable storage.
    Barrier,
}

/// Appends one flush to the journal, when a crash test asked for one.
#[inline]
pub fn journal_flush(kind: Flushed, path: &std::path::Path) {
    #[cfg(feature = "test-fault")]
    if let Some(log) = std::env::var_os("LOOM_VCS_FLUSH_LOG") {
        use std::io::Write as _;
        let tag = match kind {
            Flushed::File => "file",
            Flushed::Dir => "dir",
            Flushed::Barrier => "barrier",
        };
        let line = format!("{tag}\t{}\n", path.display());
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = f.write_all(line.as_bytes());
        }
    }
    #[cfg(not(feature = "test-fault"))]
    let _ = (kind, path);
}
