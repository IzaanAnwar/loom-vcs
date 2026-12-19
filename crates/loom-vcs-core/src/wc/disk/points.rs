//! Named points inside the backend's steps, where the disk is between two system calls a crash or another process can
//! come between. With the `test-fault` feature a crash test kills or pauses the process at one
//! (`crate::fault::kill_point`), or acts there in the same process as another process would; without it every point
//! compiles to nothing.

/// A build's number is logged and its slot not yet made.
pub const BUILD_LOGGED: &str = "disk.build.logged";
/// A build's slot is made and its identity not yet logged.
pub const BUILD_SLOT: &str = "disk.build.slot";
/// A build is about to write one of its target's files.
pub const BUILD_FILE: &str = "disk.build.file";
/// A build has written and carried everything and flushed none of it.
pub const BUILD_WRITTEN: &str = "disk.build.written";
/// A read is about to open one file whose stat moved since the last.
pub const CAPTURE_FILE: &str = "disk.capture.file";
/// A prune has moved a slot into the prune area and not yet checked what it moved.
pub const PRUNE_MOVED: &str = "disk.prune.moved";
/// A prune's walk has checked a file against what it saved and is about to unlink it.
pub const PRUNE_UNLINK: &str = "disk.prune.unlink";
/// A prune's walk has emptied a directory and is about to remove it.
pub const PRUNE_RMDIR: &str = "disk.prune.rmdir";
/// A prune has removed a generation's root and flushed nothing.
pub const PRUNE_ROOT: &str = "disk.prune.root";

/// Every point, in the order a run that builds, reads and prunes meets them.
pub const ALL: [&str; 9] = [
    BUILD_LOGGED,
    BUILD_SLOT,
    BUILD_FILE,
    BUILD_WRITTEN,
    CAPTURE_FILE,
    PRUNE_MOVED,
    PRUNE_UNLINK,
    PRUNE_RMDIR,
    PRUNE_ROOT,
];

/// Marks that the process is at `name`.
#[inline]
pub(super) fn at(name: &'static str) {
    crate::fault::kill_point(name);
    #[cfg(feature = "test-fault")]
    acts::run(name);
}

#[cfg(feature = "test-fault")]
pub use self::acts::acting_at;

#[cfg(feature = "test-fault")]
mod acts {
    use std::cell::RefCell;

    type Act = Box<dyn FnMut()>;

    thread_local! {
        static ACTS: RefCell<Vec<(&'static str, Act)>> = const { RefCell::new(Vec::new()) };
    }

    /// Runs `f`, and `act` each time this thread reaches the point `at` inside it, as another process acting at that
    /// moment would.
    pub fn acting_at<T>(at: &'static str, act: impl FnMut() + 'static, f: impl FnOnce() -> T) -> T {
        ACTS.with(|acts| acts.borrow_mut().push((at, Box::new(act))));
        let out = f();
        ACTS.with(|acts| acts.borrow_mut().retain(|(name, _)| *name != at));
        out
    }

    pub(super) fn run(name: &'static str) {
        let Some(index) = ACTS.with(|acts| acts.borrow().iter().position(|(at, _)| *at == name)) else { return };
        // The act runs outside the borrow, so it may itself reach a point.
        let (at, mut act) = ACTS.with(|acts| acts.borrow_mut().remove(index));
        act();
        ACTS.with(|acts| acts.borrow_mut().insert(index, (at, act)));
    }
}
