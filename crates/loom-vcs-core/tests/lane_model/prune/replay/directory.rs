//! Real directories, where the test process acts as the other processes at the backend's named points, and moves the
//! clock the backend reads when a prune's read starts.

use std::cell::RefCell;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use loom_vcs_core::wc::disk::{PRUNE_GRANULE, points};

use super::{Backend, Deed, Hook, World};
use crate::disk::Disk as _;
use crate::fixture::Store;
use crate::on_disk::Directory;

pub struct OnDisk {
    outside: Directory,
    deeds: Rc<RefCell<Vec<(Hook, Deed)>>>,
    /// The machine's clock as the backend reads it, in nanoseconds.
    clock: Arc<AtomicI64>,
    /// A folder of the test's own on the generations' volume, whose stamps are the volume's clock, holding the file and
    /// the empty directory it swaps in.
    own: tempfile::TempDir,
}

/// The points a deed can be scheduled at.
const POINTS: [&str; 6] = [
    points::PRUNE_MOVED,
    points::PRUNE_READ,
    points::PRUNE_SET_ASIDE,
    points::PRUNE_UNLINK,
    points::PRUNE_FIND_ROOT,
    points::PRUNE_RMDIR_ROOT,
];

/// What a kill deed unwinds the run with: the test process stands for the process killed, so the run's locks and
/// descriptors go as a dead process's would.
struct Killed;

impl OnDisk {
    /// The volume stamps a file of the test's own now, and says when.
    fn stamp(&self) -> i64 {
        let probe = self.own.path().join("clock");
        std::fs::write(&probe, b"").unwrap();
        let meta = std::fs::metadata(&probe).unwrap();
        meta.ctime() * 1_000_000_000 + meta.ctime_nsec()
    }

    /// Runs `steps` with every point of `at` acting.
    fn acting<T>(&self, at: &[&'static str], steps: Box<dyn FnOnce() -> T + '_>) -> T {
        let Some((&point, rest)) = at.split_first() else { return steps() };
        let (deeds, outside, own) = (self.deeds.clone(), self.outside.clone(), self.own.path().to_path_buf());
        let act = move |path: &str| {
            let due: Vec<Deed> = {
                let mut deeds = deeds.borrow_mut();
                let (due, later) = deeds.drain(..).partition(|(hook, _)| point_of(*hook) == (point, path));
                *deeds = later;
                due.into_iter().map(|(_, deed)| deed).collect()
            };
            for deed in due {
                act(&outside, &own, deed);
            }
        };
        points::acting_at(point, act, || self.acting(rest, steps))
    }
}

impl World for OnDisk {
    type Disk = Directory;
    const BACKEND: Backend = Backend::Directory;

    /// Sets the backend's clock to the test's, then moves it past every file the setup wrote.
    fn new(store: &mut Store<Directory>) -> Self {
        let clock = Arc::new(AtomicI64::new(0));
        let read = clock.clone();
        store.backend.settings_mut().now = Arc::new(move || i128::from(read.load(Ordering::SeqCst)));
        let own = tempfile::tempdir().unwrap();
        std::fs::write(own.path().join(FILE), FOREIGN).unwrap();
        std::fs::create_dir(own.path().join(EMPTY)).unwrap();
        let mut world = Self { outside: store.outside.clone(), deeds: Rc::default(), clock, own };
        world.tick();
        world
    }

    fn act(&mut self, deed: Deed) {
        act(&self.outside, self.own.path(), deed);
    }

    fn schedule(&mut self, hook: Hook, deed: Deed) {
        self.deeds.borrow_mut().push((hook, deed));
    }

    fn scheduled(&self) -> usize {
        self.deeds.borrow().len()
    }

    fn stepping<T>(&mut self, steps: impl FnOnce() -> T) -> Option<T> {
        let stepped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.acting(&POINTS, Box::new(steps))));
        match stepped {
            Ok(done) => Some(done),
            Err(cause) if cause.is::<Killed>() => None,
            Err(cause) => std::panic::resume_unwind(cause),
        }
    }

    /// A read is racy while a file's stamps are within the granule of its start, so with the clock one granule past
    /// a stamp the volume gave, a file stamped after that one is racy and every file stamped before is not. The volume
    /// stamps again until its stamp moves, so no write after this one shares the stamp with a write before it.
    fn tick(&mut self) {
        let before = self.stamp();
        while self.stamp() <= before {}
        let now = i128::from(before) + PRUNE_GRANULE;
        self.clock.store(i64::try_from(now).expect("nanoseconds that fit"), Ordering::SeqCst);
    }
}

/// The test's own file, holding the model's foreign bytes, and its empty directory.
const FILE: &str = "x";
const FOREIGN: &str = "9.9";
const EMPTY: &str = "e";
/// The declared cache entry's path.
const CACHE: &str = "k";

fn point_of(hook: Hook) -> (&'static str, &'static str) {
    match hook {
        Hook::Moved => (points::PRUNE_MOVED, ""),
        Hook::Read(path) => (points::PRUNE_READ, path),
        // The walk sets a saved file aside and unlinks only a cache's file.
        Hook::Unlink(path) if path == CACHE => (points::PRUNE_UNLINK, path),
        Hook::Unlink(path) => (points::PRUNE_SET_ASIDE, path),
        Hook::FindRoot => (points::PRUNE_FIND_ROOT, ""),
        Hook::RmdirRoot => (points::PRUNE_RMDIR_ROOT, ""),
    }
}

fn act(outside: &Directory, own: &Path, deed: Deed) {
    match deed {
        Deed::Write { generation, path, bytes } => outside.write(&generation, path, Some(bytes.as_bytes())).unwrap(),
        Deed::Swap { generation, path } => exchange(&outside.generation(&generation).join(path), &own.join(FILE)),
        Deed::SwapRoot { generation } => exchange(&outside.generation(&generation), &own.join(EMPTY)),
        Deed::Kill => std::panic::resume_unwind(Box::new(Killed)),
    }
}

/// Exchanges two names atomically, as a process swapping its own entry in does.
fn exchange(a: &Path, b: &Path) {
    let c = |path: &Path| CString::new(path.as_os_str().as_bytes()).unwrap();
    let (from, to) = (c(a), c(b));
    // SAFETY: two valid, NUL-terminated paths that live through the call.
    #[cfg(target_os = "macos")]
    let done = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) };
    // SAFETY: as above, both resolved from the working directory.
    #[cfg(target_os = "linux")]
    let done =
        unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_EXCHANGE) };
    assert_eq!(done, 0, "exchange {} and {}: {}", a.display(), b.display(), std::io::Error::last_os_error());
}
