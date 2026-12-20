//! What the volume holding a copy's areas can do, found by trying it once on loom's own scratch entries: the guarantees
//! a publish and a prune rest on, and the ones that only make them cheaper. `status` shows the answer, so a person
//! whose volume lacks one knows why a generation is kept or a build costs more.

use std::ffi::CStr;
use std::io;

use super::DiskBackend;
use super::area;
use super::sys::{self, Dir, Fence};
use crate::wc::clone::{self, At, Rung};
use crate::{Error, Result};

/// What the volume did when tried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Probe {
    /// Entries record when they were made. Without it a generation has no identity that outlives its inode number's
    /// reuse, so a prune keeps it.
    pub birth_time: bool,
    /// A rename can refuse to replace what is at its target. Without it a create, an archive and a prune's move are
    /// refused rather than done unsafely.
    pub exclusive_rename: bool,
    /// Two names can be exchanged in one step. Without it an update cannot publish.
    pub exchange: bool,
    /// Files share blocks when copied. Without it each build copies every byte it carries.
    pub clone: bool,
    /// How far a fence reaches.
    pub fence: Fence,
}

/// The scratch entries a probe makes and removes, beside the copies' areas.
const SCRATCH: &str = ".probe-";

impl DiskBackend {
    /// Tries each guarantee once in a scratch directory beside the copies' areas, and removes what it made.
    pub fn probe(&self) -> Result<Probe> {
        probe_in(&Dir::open(&self.settings.areas)?)
    }
}

/// Tries each guarantee once in a scratch directory made in `areas`, and removes what it made.
pub fn probe_in(areas: &Dir) -> Result<Probe> {
    let name = sys::cstring(format!("{SCRATCH}{}", area::random_hex()?).as_bytes())?;
    if !areas.mkdir_at(&name, 0o700).map_err(Error::io("make a probe's scratch directory"))? {
        return Err(Error::Unavailable("another probe's scratch directory has this name".into()));
    }
    let scratch = areas.open_at(&name).map_err(Error::io("open a probe's scratch directory"))?;
    let probe = try_each(&scratch);
    let cleared = clear(&scratch).and_then(|()| areas.rmdir_at(&name));
    let probe = probe?;
    cleared.map_err(Error::io("remove a probe's scratch directory"))?;
    Ok(probe)
}

fn try_each(dir: &Dir) -> Result<Probe> {
    let io = |what: &'static str| move |e| Error::io(what)(e);
    dir.create_file_at(c"a", b"a", 0o600).map_err(io("write a probe file"))?;
    dir.create_file_at(c"b", b"b", 0o600).map_err(io("write a probe file"))?;
    let birth_time = dir.birth_at(c"a").map_err(io("read a probe file's birth time"))?.is_some();
    let exclusive_rename = refuses_to_replace(dir).map_err(io("rename a probe file"))?;
    let exchange = match dir.exchange(c"a", dir, c"b") {
        Ok(()) => true,
        Err(e) if unsupported(&e) => false,
        Err(e) => return Err(io("exchange two probe files")(e)),
    };
    let ladder = clone::file_ladder();
    let clone = match clone::clone_file_at(At::new(dir, c"a"), At::new(dir, c"c"), 0o600, &ladder[..1]) {
        Ok(rung) => rung != Rung::Copy,
        Err(e) if unsupported(&e) || e.raw_os_error() == Some(libc::EXDEV) => false,
        Err(e) => return Err(io("clone a probe file")(e)),
    };
    let fence = sys::fence_reach(dir).map_err(io("fence a probe directory"))?;
    Ok(Probe { birth_time, exclusive_rename, exchange, clone, fence })
}

/// Whether a rename onto a taken name is refused, and a rename onto a free one is done.
fn refuses_to_replace(dir: &Dir) -> io::Result<bool> {
    match dir.rename_no_replace(c"a", dir, c"b") {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
        Err(e) if unsupported(&e) => return Ok(false),
        Err(e) => return Err(e),
        Ok(()) => return Ok(false),
    }
    dir.rename_no_replace(c"a", dir, c"d")?;
    sys::rename_at(dir, c"d", c"a")?;
    Ok(true)
}

fn unsupported(e: &io::Error) -> bool {
    e.raw_os_error().is_some_and(|n| [libc::ENOTSUP, libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP].contains(&n))
}

/// Removes the probe's own files: only names it made, never anything else.
fn clear(dir: &Dir) -> io::Result<()> {
    for name in [c"a", c"b", c"c", c"d"] as [&CStr; 4] {
        match dir.unlink_at(name) {
            Err(e) if !sys::is_missing(&e) => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wc::disk::Settings;

    #[test]
    fn a_probe_answers_on_a_scratch_volume_and_leaves_nothing_behind() {
        let scratch = tempfile::tempdir().unwrap();
        let backend = DiskBackend::new(Settings::new(scratch.path().into(), scratch.path().into()));
        let probe = backend.probe().unwrap();
        assert!(probe.exclusive_rename && probe.exchange, "{probe:?}");
        #[cfg(target_os = "macos")]
        assert_eq!(
            (probe.birth_time, probe.clone, probe.fence),
            (true, true, Fence::Stable),
            "APFS records birth times, clones and flushes the drive's cache"
        );
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0, "the probe removed what it made");
    }
}
