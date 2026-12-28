//! Which retired generations a save reads. Walking every retired generation at every save would make a save cost the
//! copy's history. A writer reaches a retired generation through what it holds there, a current directory, a
//! descriptor or a mapping, and the holder scan sees those. So a generation is watched from its build, a save reads
//! each watched one, and a capture taken while no process was seen holding it ends the watch. A holder seen later
//! starts it again.
//!
//! Each watch counts the scans that saw a holder, and a listing hands that count to the capture as its epoch, so a
//! capture listed before a later sighting cannot end the watch. A write by a process that came and went between two
//! scans is not read by a save; it stays in the generation, and a prune, which reads every generation whole, saves it.
//!
//! A mark beside the watches says they are whole. A directory without it was lost and made again, or emptied, so which
//! generations were watched is unknown, and every retired generation is watched again.

use std::ffi::{CStr, CString};
use std::io::{self, Read as _, Write as _};

use super::sys::{self, Dir};
use crate::lanes::backend::Epoch;
use crate::lanes::ids::GenId;

/// Present while every watch loom set is still in the directory.
const WHOLE: &CStr = c"watches.whole";

/// The watches of one copy's generations, one file each in its area's `stats` directory.
pub struct Watches<'a> {
    pub dir: &'a Dir,
}

impl Watches<'_> {
    /// How many scans have seen a process holding the generation, if it is watched. A torn count reads as none seen,
    /// which only lists the generation once more.
    pub fn of(&self, generation: GenId) -> io::Result<Option<u64>> {
        let mut text = String::new();
        match self.dir.open_file_at(&name(generation)) {
            Ok(mut file) => file.read_to_string(&mut text)?,
            Err(e) if sys::is_missing(&e) => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(text.trim().parse().unwrap_or(0)))
    }

    /// Watches the generation, with how many scans have seen a holder.
    pub fn set(&self, generation: GenId, sightings: u64) -> io::Result<()> {
        self.dir.truncate_at(&name(generation), 0o600)?.write_all(sightings.to_string().as_bytes())
    }

    /// Whether every watch loom set is still here.
    pub fn whole(&self) -> io::Result<bool> {
        match self.dir.open_file_at(WHOLE) {
            Ok(_) => Ok(true),
            Err(e) if sys::is_missing(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Watches each of `generations`, then marks the watches whole, so a crash between the two only watches them again.
    pub fn rebuild(&self, generations: impl IntoIterator<Item = GenId>) -> io::Result<()> {
        for generation in generations {
            self.set(generation, 0)?;
        }
        self.dir.truncate_at(WHOLE, 0o600)?.sync_all()
    }

    pub fn end(&self, generation: GenId) -> io::Result<()> {
        match self.dir.unlink_at(&name(generation)) {
            Err(e) if !sys::is_missing(&e) => Err(e),
            _ => Ok(()),
        }
    }
}

/// The epoch a listing gives a watched generation: the sightings so far, and whether this listing saw a holder. It
/// grows with every sighting.
pub fn epoch(sightings: u64, held: bool) -> Epoch {
    Epoch(sightings * 2 + u64::from(held))
}

/// Whether a capture listed at `epoch` ends a watch that now counts `sightings`: its listing saw no holder, and no scan
/// has seen one since.
pub fn ends(epoch: Epoch, sightings: Option<u64>) -> bool {
    epoch.0.is_multiple_of(2) && sightings == Some(epoch.0 / 2)
}

fn name(generation: GenId) -> CString {
    CString::new(format!("{generation}.watch")).expect("digits hold no NUL")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_capture_listed_with_no_holder_and_none_seen_since_ends_a_watch() {
        assert!(ends(epoch(0, false), Some(0)), "never held");
        assert!(ends(epoch(3, false), Some(3)), "the last holder left before the listing");
        assert!(!ends(epoch(3, true), Some(3)), "a holder was seen at the listing");
        assert!(!ends(epoch(3, false), Some(4)), "a holder was seen after the listing");
        assert!(!ends(epoch(0, false), None), "no longer watched");
        assert!(epoch(3, false) < epoch(3, true) && epoch(3, true) < epoch(4, false), "epochs grow with sightings");
    }

    #[test]
    fn a_watch_reads_back_and_ends() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        let watches = Watches { dir: &dir };
        assert_eq!(watches.of(GenId(3)).unwrap(), None);
        watches.set(GenId(3), 0).unwrap();
        assert_eq!(watches.of(GenId(3)).unwrap(), Some(0));
        watches.set(GenId(3), 12).unwrap();
        assert_eq!(watches.of(GenId(3)).unwrap(), Some(12));
        std::fs::write(scratch.path().join("3.watch"), b"").unwrap();
        assert_eq!(watches.of(GenId(3)).unwrap(), Some(0), "a torn count");
        watches.end(GenId(3)).unwrap();
        watches.end(GenId(3)).unwrap();
        assert_eq!(watches.of(GenId(3)).unwrap(), None);
    }

    #[test]
    fn watches_are_whole_only_once_rebuilt_and_a_rebuild_watches_each_generation_it_names() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        let watches = Watches { dir: &dir };
        assert!(!watches.whole().unwrap(), "a directory with no mark");
        watches.set(GenId(2), 5).unwrap();
        watches.rebuild([GenId(3), GenId(4)]).unwrap();
        assert!(watches.whole().unwrap());
        assert_eq!(watches.of(GenId(2)).unwrap(), Some(5), "a watch it does not name stays as it was");
        assert_eq!((watches.of(GenId(3)).unwrap(), watches.of(GenId(4)).unwrap()), (Some(0), Some(0)));
        std::fs::remove_file(scratch.path().join("watches.whole")).unwrap();
        assert!(!watches.whole().unwrap(), "emptied by hand");
    }
}
