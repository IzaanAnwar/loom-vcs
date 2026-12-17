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
    /// Everything queued before this point reaches stable storage before anything after it.
    Order,
    /// Everything queued before this point is on stable storage.
    Barrier,
}

/// Which file this is, whatever its name: it stays the same when the file is renamed or rewritten in place.
#[cfg(feature = "test-fault")]
pub fn file_key(meta: &std::fs::Metadata) -> String {
    let nanos = |t: std::io::Result<std::time::SystemTime>| {
        t.ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
    };
    #[cfg(unix)]
    let number = std::os::unix::fs::MetadataExt::ino(meta);
    // The standard library does not give a file's number there; the creation time is kept by a rename too.
    #[cfg(not(unix))]
    let number = 0;
    format!("{number}.{}", nanos(meta.created()))
}

/// Which content of which file this is.
#[cfg(feature = "test-fault")]
pub fn content_key(meta: &std::fs::Metadata) -> String {
    let modified = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    format!("{}.{}.{}", file_key(meta), meta.len(), modified.map_or(0, |d| d.as_nanos()))
}

/// Appends one flush to the journal, when a crash test asked for one: a file with the content it has now, a directory
/// with the entries it has now.
#[inline]
pub fn journal_flush(kind: Flushed, path: &std::path::Path) {
    #[cfg(feature = "test-fault")]
    if let Some(log) = std::env::var_os("LOOM_VCS_FLUSH_LOG") {
        use std::io::Write as _;
        let mut line = match kind {
            Flushed::File => format!("file\t{}", path.display()),
            Flushed::Dir => format!("dir\t{}", path.display()),
            Flushed::Order => format!("order\t{}", path.display()),
            Flushed::Barrier => format!("barrier\t{}", path.display()),
        };
        if let Ok(meta) = path.symlink_metadata() {
            let key = if kind == Flushed::File { content_key(&meta) } else { file_key(&meta) };
            line.push_str(&format!("\t{key}"));
        }
        for entry in std::fs::read_dir(path).into_iter().flatten().flatten().filter(|_| kind == Flushed::Dir) {
            if let Ok(meta) = entry.metadata() {
                line.push_str(&format!("\t{}={}", entry.file_name().to_string_lossy(), file_key(&meta)));
            }
        }
        line.push('\n');
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = f.write_all(line.as_bytes());
        }
    }
    #[cfg(not(feature = "test-fault"))]
    let _ = (kind, path);
}

/// Runs `git`, which flushes what it writes before it names it (`git_cmd`), and journals the refs and objects it made.
#[inline]
pub(crate) fn journal_git<T>(git_dir: &std::path::Path, git: impl FnOnce() -> T) -> T {
    #[cfg(feature = "test-fault")]
    if std::env::var_os("LOOM_VCS_FLUSH_LOG").is_some() {
        fn files(dir: &std::path::Path, out: &mut std::collections::BTreeMap<std::path::PathBuf, String>) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                match entry.metadata() {
                    Ok(meta) if meta.is_dir() => files(&entry.path(), out),
                    Ok(meta) => drop(out.insert(entry.path(), content_key(&meta))),
                    Err(_) => {}
                }
            }
        }
        let list = || {
            let mut out = Default::default();
            ["refs", "objects"].iter().for_each(|dir| files(&git_dir.join(dir), &mut out));
            out
        };
        let before = list();
        let done = git();
        list().iter().filter(|(path, key)| before.get(*path) != Some(key)).for_each(|(path, _)| {
            journal_flush(Flushed::File, path);
        });
        journal_flush(Flushed::Order, git_dir);
        return done;
    }
    #[cfg(not(feature = "test-fault"))]
    let _ = git_dir;
    git()
}
