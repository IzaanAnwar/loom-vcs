//! A fault in loom-vcs: a panic, or a command that reports `bug`. Either way the person gets exit 1 and a report file,
//! never a backtrace in their terminal or a half-written JSON object.

use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::SystemTime;

thread_local! {
    /// Set while this thread runs inside [`catch`], which then owns its panics; panics elsewhere go to the hook before.
    static CATCHING: Cell<bool> = const { Cell::new(false) };
    static PANIC: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Runs `f`, turning a panic into its message, location and backtrace.
pub fn catch<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            if CATCHING.get() {
                let text = format!("{info}\n\n{}", Backtrace::force_capture());
                PANIC.set(Some(text));
            } else {
                previous(info);
            }
        }));
    });
    CATCHING.set(true);
    let result = panic::catch_unwind(AssertUnwindSafe(f));
    CATCHING.set(false);
    result.map_err(|_| PANIC.take().unwrap_or_else(|| "a panic".to_owned()))
}

/// Writes a report into `dir` and returns its path, or `None` when none could be written.
pub fn report(dir: &Path, now: SystemTime, command: &str, text: &str) -> Option<PathBuf> {
    fs::create_dir_all(dir).ok()?;
    let secs = now.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let stem = format!("{secs}-{}", std::process::id());
    (0..100).find_map(|n| {
        let path = dir.join(if n == 0 { format!("{stem}.txt") } else { format!("{stem}-{n}.txt") });
        let mut file = OpenOptions::new().write(true).create_new(true).open(&path).ok()?;
        let body = format!("loom-vcs {}\ncommand: {command}\n\n{text}\n", env!("CARGO_PKG_VERSION"));
        file.write_all(body.as_bytes()).ok()?;
        Some(path)
    })
}

/// Where reports go: under the XDG state directory, or the platform's local data.
pub fn reports_dir() -> Option<PathBuf> {
    let absolute = |var| std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute());
    let base = absolute("XDG_STATE_HOME")
        .or_else(|| if cfg!(windows) { absolute("LOCALAPPDATA") } else { None })
        .or_else(|| absolute("HOME").map(|home| home.join(".local").join("state")))?;
    Some(base.join("loom-vcs").join("bugs"))
}
