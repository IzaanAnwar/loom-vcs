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
/// A prune has looked at every process for holders of a generation and not yet checked where its root is.
pub const PRUNE_SCANNED: &str = "disk.prune.scanned";
/// A prune has moved a slot into the prune area and not yet checked what it moved.
pub const PRUNE_MOVED: &str = "disk.prune.moved";
/// A prune's read has read one file whole and not yet taken the file's stat again.
pub const PRUNE_READ: &str = "disk.prune.read";
/// A prune has flushed the record of what it saved of a generation's files and set none of them aside yet.
pub const PRUNE_ASIDE_RECORDED: &str = "disk.prune.aside_recorded";
/// A prune's walk has checked a file against what it saved and is about to set it aside.
pub const PRUNE_SET_ASIDE: &str = "disk.prune.set_aside";
/// A prune's walk has checked a link or a cache's file against what it saved and is about to unlink it.
pub const PRUNE_UNLINK: &str = "disk.prune.unlink";
/// A prune's walk has emptied a directory and is about to remove it.
pub const PRUNE_RMDIR: &str = "disk.prune.rmdir";
/// A prune has recorded that it removes a generation's root and not yet looked for the root.
pub const PRUNE_FIND_ROOT: &str = "disk.prune.find_root";
/// A prune has found the generation's root at its name in the prune area and is about to remove it.
pub const PRUNE_RMDIR_ROOT: &str = "disk.prune.rmdir_root";
/// A prune has removed a generation's root and flushed nothing.
pub const PRUNE_ROOT: &str = "disk.prune.root";
/// A later run holds the lease on a set-aside file, has read it and found the saved bytes, and is about to unlink it.
pub const PRUNE_LEASED: &str = "disk.prune.leased";
/// A later run has unlinked a set-aside file and not yet checked that its lease held.
pub const PRUNE_FREED: &str = "disk.prune.freed";
/// A later run has written the set-aside record without what it freed and not yet put it in place.
pub const PRUNE_RECORD_REWRITTEN: &str = "disk.prune.record_rewritten";

/// Every point, in the order a run that builds, reads and prunes meets them, then those of the run after it.
pub const ALL: [&str; 18] = [
    BUILD_LOGGED,
    BUILD_SLOT,
    BUILD_FILE,
    BUILD_WRITTEN,
    CAPTURE_FILE,
    PRUNE_SCANNED,
    PRUNE_MOVED,
    PRUNE_READ,
    PRUNE_ASIDE_RECORDED,
    PRUNE_SET_ASIDE,
    PRUNE_UNLINK,
    PRUNE_RMDIR,
    PRUNE_FIND_ROOT,
    PRUNE_RMDIR_ROOT,
    PRUNE_ROOT,
    PRUNE_LEASED,
    PRUNE_FREED,
    PRUNE_RECORD_REWRITTEN,
];

/// Marks that the process is at `name`.
#[inline]
pub(super) fn at(name: &'static str) {
    at_entry(name, "");
}

/// Marks that the process is at `name` while it handles the entry at `path` inside a generation.
#[inline]
pub(super) fn at_entry(name: &'static str, path: &str) {
    crate::fault::kill_point(name);
    #[cfg(feature = "test-fault")]
    acts::run(name, path);
    #[cfg(not(feature = "test-fault"))]
    let _ = path;
}

#[cfg(feature = "test-fault")]
pub use self::acts::acting_at;

#[cfg(feature = "test-fault")]
mod acts {
    use std::cell::RefCell;

    type Act = Box<dyn FnMut(&str)>;

    thread_local! {
        static ACTS: RefCell<Vec<(&'static str, Act)>> = const { RefCell::new(Vec::new()) };
    }

    /// Runs `f`, and `act` each time this thread reaches the point `at` inside it, as another process acting at that
    /// moment would. The act is told the path of the entry the point handles, empty at a point that handles none.
    pub fn acting_at<T>(at: &'static str, act: impl FnMut(&str) + 'static, f: impl FnOnce() -> T) -> T {
        ACTS.with(|acts| acts.borrow_mut().push((at, Box::new(act))));
        let _registered = Registered(at);
        f()
    }

    /// Takes the acts at a point off when `acting_at` ends, also when an act stops the run by unwinding, as a test
    /// that stands for a kill does: no later run on this thread meets them.
    struct Registered(&'static str);

    impl Drop for Registered {
        fn drop(&mut self) {
            ACTS.with(|acts| acts.borrow_mut().retain(|(name, _)| *name != self.0));
        }
    }

    pub(super) fn run(name: &'static str, path: &str) {
        let Some(index) = ACTS.with(|acts| acts.borrow().iter().position(|(at, _)| *at == name)) else { return };
        // The act runs outside the borrow, so it may itself reach a point.
        let (at, mut act) = ACTS.with(|acts| acts.borrow_mut().remove(index));
        act(path);
        ACTS.with(|acts| acts.borrow_mut().insert(index, (at, act)));
    }
}
