//! Where a reclaim of a retired generation stands, from what is found: the reclaim recovery rows.
//!
//! A reclaim renames the generation into `reclaim/<generation>`, vetoes it if any process is seen holding it, takes the final
//! capture, checks a proof, durably marks the retired entry `unlinking`, unlinks, and removes the entry. A cut can stop
//! it anywhere; the next attempt starts from the row for what it finds.
//!
//! Status: planned, design under review. Freeing retired generations, and the proofs it rests on, may be replaced by
//! freeing only when the copy's owner asks. Nothing on disk runs this yet: only the in-memory reference backend does.

/// What is at one of the two places a retired generation can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Here {
    Absent,
    /// The retired generation itself, by identity.
    It,
    /// Something else: an old path recreated by a process that held it.
    Foreign,
}

/// What a reclaim attempt finds, by identity, and the retired entry's mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Evidence {
    pub in_slot: Here,
    pub in_reclaim: Here,
    pub unlinking: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Start {
    /// Nothing started, or it was undone: a reclaim begins with the rename into `reclaim/`.
    FromSlot,
    /// Cut between the rename and the mark: resume at the veto. If the proof fails now, rename it back to its slot,
    /// never over anything.
    AtVeto,
    /// Cut after the mark: never renamed back. Capture what remains without inferring deletions, then prove again.
    RemainsAfterMark,
    /// The unlinks finished and the entry was not yet removed: remove it.
    RemoveEntry,
    /// The generation is in neither place and was never marked: a volume that lost it, such as tmpfs after a reboot,
    /// or an area removed by hand. Report it, record that nothing beyond the last capture remained, remove the entry.
    Gone,
    /// It is in both places at once, which no step leaves: act on nothing and report.
    Refuse,
    /// It is in its slot and something else holds its reclaim path: it stays in its slot, kept, until that entry is
    /// gone. The entry is foreign: kept, captured and reported.
    Blocked,
}

/// The row for the evidence, and whether something foreign was found in either place (kept, captured, reported).
pub fn start(found: Evidence) -> (Start, bool) {
    let foreign = found.in_slot == Here::Foreign || found.in_reclaim == Here::Foreign;
    let row = match (found.in_slot == Here::It, found.in_reclaim == Here::It, found.unlinking) {
        (true, true, _) => Start::Refuse,
        (true, false, false) if found.in_reclaim == Here::Foreign => Start::Blocked,
        (true, false, false) => Start::FromSlot,
        (true, false, true) => Start::Refuse,
        (false, true, false) => Start::AtVeto,
        (false, true, true) => Start::RemainsAfterMark,
        (false, false, true) => Start::RemoveEntry,
        (false, false, false) => Start::Gone,
    };
    (row, foreign)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(in_slot: Here, in_reclaim: Here, unlinking: bool) -> (Start, bool) {
        start(Evidence { in_slot, in_reclaim, unlinking })
    }

    #[test]
    fn every_row_is_decided_as_written() {
        use Here::{Absent, Foreign, It};
        assert_eq!(at(It, Absent, false), (Start::FromSlot, false));
        assert_eq!(at(Absent, It, false), (Start::AtVeto, false));
        assert_eq!(at(Absent, It, true), (Start::RemainsAfterMark, false));
        assert_eq!(at(Absent, Absent, true), (Start::RemoveEntry, false));
        assert_eq!(at(Absent, Absent, false), (Start::Gone, false));
        assert_eq!(at(It, It, false), (Start::Refuse, false));
        assert_eq!(at(Foreign, It, false), (Start::AtVeto, true));
        assert_eq!(at(It, Foreign, false), (Start::Blocked, true));
        assert_eq!(at(Foreign, Absent, false), (Start::Gone, true));
    }

    /// Once marked, the generation may be partly unlinked; renaming it back would make a copy that lost files.
    #[test]
    fn a_marked_generation_is_never_started_over_from_its_slot() {
        for in_slot in [Here::Absent, Here::It, Here::Foreign] {
            for in_reclaim in [Here::Absent, Here::It, Here::Foreign] {
                let (row, _) = at(in_slot, in_reclaim, true);
                assert!(!matches!(row, Start::FromSlot | Start::AtVeto | Start::Gone), "{in_slot:?} {in_reclaim:?}");
            }
        }
    }
}
