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
//! Only a written record vouches that a save may skip a generation: a capture that ends a watch leaves a mark that it
//! was captured, and a generation without one is watched. A count beside a mark also watches it, so a crash between
//! writing one and removing the other leaves the generation watched. A lost or emptied directory, or a lost mark, only
//! reads a generation once more.

use std::ffi::{CStr, CString};
use std::io::{self, Read as _, Write as _};

use super::sys::{self, Dir};
use crate::lanes::backend::Epoch;
use crate::lanes::ids::GenId;

/// The watches of one copy's generations, two files each at most in its area's `stats` directory: the count of scans
/// that saw a holder, and the mark that a capture ended the watch.
pub struct Watches<'a> {
    pub dir: &'a Dir,
}

impl Watches<'_> {
    /// How many scans have seen a process holding the generation, while it is watched: `None` once a capture ended the
    /// watch. A torn or missing count reads as none seen, which only lists the generation once more.
    pub fn of(&self, generation: GenId) -> io::Result<Option<u64>> {
        let mut text = String::new();
        match self.dir.open_file_at(&name(generation, SEEN)) {
            Ok(mut file) => file.read_to_string(&mut text)?,
            Err(e) if sys::is_missing(&e) => {
                return Ok(match exists(self.dir, &name(generation, CAPTURED))? {
                    true => None,
                    false => Some(0),
                });
            }
            Err(e) => return Err(e),
        };
        Ok(Some(text.trim().parse().unwrap_or(0)))
    }

    /// Watches the generation, with how many scans have seen a holder.
    pub fn set(&self, generation: GenId, sightings: u64) -> io::Result<()> {
        self.dir.truncate_at(&name(generation, SEEN), 0o600)?.write_all(sightings.to_string().as_bytes())?;
        unlink(self.dir, &name(generation, CAPTURED))
    }

    /// Ends the watch: a capture read the generation and no holder has been seen since its listing.
    pub fn end(&self, generation: GenId) -> io::Result<()> {
        drop(self.dir.truncate_at(&name(generation, CAPTURED), 0o600)?);
        unlink(self.dir, &name(generation, SEEN))
    }

    /// Removes what the watch keeps of a generation that is gone.
    pub fn forget(&self, generation: GenId) -> io::Result<()> {
        unlink(self.dir, &name(generation, SEEN))?;
        unlink(self.dir, &name(generation, CAPTURED))
    }
}

/// The suffix of a watch's count of sightings.
const SEEN: &str = "watch";
/// The suffix of the mark that a capture ended a watch.
const CAPTURED: &str = "captured";

fn exists(dir: &Dir, name: &CStr) -> io::Result<bool> {
    match dir.open_file_at(name) {
        Ok(_) => Ok(true),
        Err(e) if sys::is_missing(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

fn unlink(dir: &Dir, name: &CStr) -> io::Result<()> {
    match dir.unlink_at(name) {
        Err(e) if !sys::is_missing(&e) => Err(e),
        _ => Ok(()),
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

fn name(generation: GenId, suffix: &str) -> CString {
    CString::new(format!("{generation}.{suffix}")).expect("digits and a suffix hold no NUL")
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
    fn a_generation_is_watched_until_a_capture_ends_it_and_a_sighting_starts_it_again() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        let watches = Watches { dir: &dir };
        assert_eq!(watches.of(GenId(3)).unwrap(), Some(0), "nothing written down vouches for it");
        watches.set(GenId(3), 12).unwrap();
        assert_eq!(watches.of(GenId(3)).unwrap(), Some(12));
        std::fs::write(scratch.path().join("3.watch"), b"").unwrap();
        assert_eq!(watches.of(GenId(3)).unwrap(), Some(0), "a torn count");
        watches.end(GenId(3)).unwrap();
        assert_eq!(watches.of(GenId(3)).unwrap(), None);
        watches.set(GenId(3), 1).unwrap();
        assert_eq!(watches.of(GenId(3)).unwrap(), Some(1), "a holder seen after the capture");
        watches.end(GenId(3)).unwrap();
        watches.forget(GenId(3)).unwrap();
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0, "nothing kept of a generation gone");
    }

    #[test]
    fn a_lost_mark_only_reads_a_generation_once_more() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        let watches = Watches { dir: &dir };
        watches.end(GenId(4)).unwrap();
        assert_eq!(watches.of(GenId(4)).unwrap(), None);
        std::fs::remove_file(scratch.path().join("4.captured")).unwrap();
        assert_eq!(watches.of(GenId(4)).unwrap(), Some(0));
    }

    #[test]
    fn a_count_beside_a_mark_watches_the_generation() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        let watches = Watches { dir: &dir };
        watches.end(GenId(5)).unwrap();
        std::fs::write(scratch.path().join("5.watch"), b"2").unwrap();
        assert_eq!(watches.of(GenId(5)).unwrap(), Some(2), "a crash before the mark or the count was removed");
    }
}
