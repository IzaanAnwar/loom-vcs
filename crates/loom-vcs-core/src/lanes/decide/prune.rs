//! The decisions of a prune: where a run resumes, which read files join the capture set, which entries the delete
//! walk may set aside, and which set-aside entries a later run may free.
//!
//! A prune runs only when a person or an agent asks for it. It moves a retired generation from its slot into the
//! prune area, saves what it can read, records that removal began, sets aside only what it saved, then removes the
//! root. The record holds the state and the generation's identity, never a location: every run looks for the
//! generation by identity and starts from the row for what it finds.
//!
//! A file is never unlinked where it was saved. The walk renames it into the copy's set-aside area, which no working
//! directory inside a generation reaches, and a later run unlinks it only once its bytes, read while no other process
//! held it open or mapped, are the bytes that were saved. Stamps prove nothing here: a write through a page that is
//! already dirty moves none.

/// A retired generation's prune state, recorded durably with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum State {
    /// Nothing was removed.
    Retired,
    /// A capture is saved and the delete walk may have removed entries.
    Removing,
    /// The delete walk finished: only the root's removal remains.
    RootRemoving,
}

/// Where a run found the generation, by identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Location {
    Slot,
    Prune { empty: bool },
    Nowhere,
}

/// Which absent files a capture records as deletions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Capture {
    /// Nothing was removed yet, so every file absent since the last capture is a deletion.
    Whole,
    /// The walk may have removed files: no absent file is a deletion, and the capture saves against the last one.
    AfterRemovalBegan,
}

/// What a run does first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Next {
    /// Move it from its slot into the prune area, fence both, then capture.
    Move(Capture),
    Capture(Capture),
    RemoveRoot,
    /// It is nowhere loom keeps generations: report it, forget its build, then clear the record. If it comes back, the
    /// area sweep finds a foreign entry and backs it up. A root gone while its removal is recorded was removed by a run
    /// or moved out by another process, and nothing tells which, so it is never reported freed.
    Missing,
}

/// The resume row for the recorded state and where the generation was found.
pub fn next(state: State, at: Location) -> Next {
    let capture = if state == State::Retired { Capture::Whole } else { Capture::AfterRemovalBegan };
    match (state, at) {
        (_, Location::Slot) => Next::Move(capture),
        (State::RootRemoving, Location::Prune { empty: true }) => Next::RemoveRoot,
        (_, Location::Prune { .. }) => Next::Capture(capture),
        (_, Location::Nowhere) => Next::Missing,
    }
}

/// Why an entry stays in place. Each one is named in the report, and the next run looks at it again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Left {
    /// Its identity is not in the capture set: it arrived after the capture.
    UnknownIdentity,
    /// It could not be opened or read, or the descriptor was not the entry just looked at.
    Unreadable,
    /// It changed while it was read.
    Unstable,
    /// It was modified within one timestamp granule of the read's start, so a same-size write could go unseen.
    Racy,
    /// Its ctime differs from the one recorded at capture: the next run saves the new bytes.
    ChangedAfterCapture,
    /// Neither the change nor the backup this run saved holds its bytes, so removing it would lose them.
    NotSaved,
    OtherMount,
    /// A directory was replaced between its check and its open.
    SwappedBeforeOpen,
    NotEmpty,
    Denied {
        errno: i32,
    },
    Busy,
    DescriptorLimit,
    /// Another process holds it open or mapped, so its bytes could still move: the next run tries again.
    InUse,
    /// On a volume without leases, the look at the processes could not see every one of this user's, so who holds it
    /// is unknown: it is kept, and the generation's report names the processes that refused.
    HoldersUnknown,
    /// Nothing proves it unused in its volume now, which another machine may write: it is kept, and the report says
    /// why.
    Unproven,
}

/// What the set-aside area's record says of one entry, with the content type the backend compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Aside<C> {
    /// A file whose bytes are saved, with the content that was saved.
    Saved(C),
    /// A directory under a declared cache, whose tools rebuild it: nothing in it is saved.
    Cache,
    /// An entry no record named, backed up once: it is never freed.
    BackedUp,
}

/// What a run found at one set-aside entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AsideFound<C> {
    /// What the record says of it; `None` when no record names it.
    pub recorded: Option<Aside<C>>,
    pub holding: Holding,
    /// Its content as read while nobody else held it; `None` when it could not be read.
    pub content: Option<C>,
}

/// Whether another process may hold a set-aside entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Holding {
    /// No other process holds it open or mapped: a write lease was granted, or, on a volume without leases, a complete
    /// look at the processes saw none and no one but its owner may write it.
    Nobody,
    /// A lease was refused, or the look saw a process that can write it, or someone else may write it.
    Someone,
    /// On a volume without leases, the look at the processes was incomplete.
    Unknown,
}

/// What a run does with a set-aside entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Free {
    /// Unlink it, while still nobody else holds it.
    Free,
    /// Back up the bytes read, and record them saved once that backup is committed; the entry waits for a later run.
    BackUp,
    Keep(Left),
}

/// Whether a set-aside entry may be freed. A file goes only when its bytes, read while no other process held it, are
/// the bytes the record says were saved: whatever moved them since is saved first. An entry no record names is backed
/// up and kept, since nothing shows loom set it aside.
pub fn may_free<C: Eq>(found: &AsideFound<C>) -> Free {
    match &found.recorded {
        None => Free::BackUp,
        Some(Aside::BackedUp) => Free::Keep(Left::UnknownIdentity),
        Some(Aside::Cache) => Free::Free,
        Some(Aside::Saved(_)) if found.holding == Holding::Someone => Free::Keep(Left::InUse),
        Some(Aside::Saved(_)) if found.holding == Holding::Unknown => Free::Keep(Left::HoldersUnknown),
        Some(Aside::Saved(saved)) => match &found.content {
            None => Free::Keep(Left::Unreadable),
            Some(content) if content == saved => Free::Free,
            Some(_) => Free::BackUp,
        },
    }
}

/// What one `stat` showed. Times are nanoseconds since the Unix epoch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Stat<I> {
    pub identity: I,
    pub size: u64,
    pub mtime: i128,
    pub ctime: i128,
}

/// One regular file's read: `statx` before opening it, `fstat` on the descriptor right after opening, `fstat` after
/// reading it in full, and when the read started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Read<I> {
    pub before: Stat<I>,
    pub opened: Stat<I>,
    pub after: Stat<I>,
    pub started: i128,
    /// The file system's timestamp granularity.
    pub granule: i128,
}

/// What the capture set holds for one identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Captured {
    /// Saved: its bytes as read, with the ctime that held across the read. Directories and entries with no bytes to
    /// read are saved by their kind.
    Saved { ctime: i128 },
    /// Left in place, for the reason given.
    Left(Left),
}

/// Whether a read file joins the capture set. Its identity is the descriptor's, so the bytes saved are the bytes of
/// the file the walk later removes. A write that landed during the read, or so soon after its start that the
/// timestamps cannot tell, leaves the file for the next run.
pub fn admit<I: Eq>(read: &Read<I>) -> Captured {
    let Read { before, opened, after, started, granule } = read;
    if opened.identity != before.identity {
        return Captured::Left(Left::Unreadable);
    }
    if after != opened {
        return Captured::Left(Left::Unstable);
    }
    if after.mtime.max(after.ctime) > started - granule {
        return Captured::Left(Left::Racy);
    }
    Captured::Saved { ctime: after.ctime }
}

/// What the delete walk found at one name, from `statx` without following links.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Met {
    pub directory: bool,
    pub same_mount: bool,
    pub ctime: i128,
}

/// What keeps a file's bytes once the walk removes it, found by content in what the run's commit saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Held {
    /// The committed capture or the saved backup holds these exact bytes at this path. The capture reaches the change
    /// through the carry, which keeps both sides of a conflict whole, so "saved" holds only while that merge does.
    Saved,
    /// Nothing saved holds them, and the path is under a declared cache, which its tools rebuild.
    Cache,
    Nowhere,
}

/// Whether the delete walk may remove what it met. Only what the capture saved, unchanged since, is removed, and a
/// file only while what the commit saved holds its bytes: the capture set says the read was sound, and `held` that
/// nothing is lost, so a file the set and the saved trees disagree about stays.
pub fn may_remove(met: Met, captured: Option<Captured>, held: Held) -> Result<(), Left> {
    if !met.same_mount {
        return Err(Left::OtherMount);
    }
    match captured {
        None => Err(Left::UnknownIdentity),
        Some(Captured::Left(why)) => Err(why),
        Some(Captured::Saved { .. }) if met.directory => Ok(()),
        Some(Captured::Saved { ctime }) if ctime != met.ctime => Err(Left::ChangedAfterCapture),
        Some(Captured::Saved { .. }) if held == Held::Nowhere => Err(Left::NotSaved),
        Some(Captured::Saved { .. }) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: i128 = 1_000_000_000;

    fn stat(identity: u64, ctime: i128) -> Stat<u64> {
        Stat { identity, size: 4, mtime: ctime, ctime }
    }

    fn read(before: Stat<u64>, opened: Stat<u64>, after: Stat<u64>) -> Captured {
        admit(&Read { before, opened, after, started: 10 * SECOND, granule: SECOND })
    }

    const STATES: [State; 3] = [State::Retired, State::Removing, State::RootRemoving];
    const LOCATIONS: [Location; 4] =
        [Location::Slot, Location::Prune { empty: false }, Location::Prune { empty: true }, Location::Nowhere];

    /// Wherever the generation is found with files in it, a run moves it into the prune area or captures it there, so
    /// its bytes are saved before anything is removed.
    #[test]
    fn a_generation_found_with_files_is_saved_first() {
        for state in STATES {
            assert!(matches!(next(state, Location::Slot), Next::Move(_)), "{state:?}");
            assert!(matches!(next(state, Location::Prune { empty: false }), Next::Capture(_)), "{state:?}");
        }
    }

    /// Before removal began every file is still there, so a capture reads what is absent as deleted.
    #[test]
    fn a_run_before_removal_began_captures_whole() {
        for at in [Location::Slot, Location::Prune { empty: false }, Location::Prune { empty: true }] {
            assert!(matches!(next(State::Retired, at), Next::Move(Capture::Whole) | Next::Capture(Capture::Whole)));
        }
    }

    /// Only a walk that finished goes on to the root.
    #[test]
    fn only_a_finished_walk_removes_the_root() {
        for (state, at) in STATES.into_iter().flat_map(|s| LOCATIONS.map(|at| (s, at))) {
            if next(state, at) == Next::RemoveRoot {
                assert_eq!(state, State::RootRemoving, "{at:?}");
            }
        }
    }

    /// The rows the properties above leave open, each with why.
    #[test]
    fn the_rows_for_an_empty_root_and_a_vanished_generation() {
        // The walk finished and left the root empty: only its removal remains.
        assert_eq!(next(State::RootRemoving, Location::Prune { empty: true }), Next::RemoveRoot);
        // An empty root before the walk finished is captured, never removed: only the walk's finish says all was saved.
        for state in [State::Retired, State::Removing] {
            assert!(matches!(next(state, Location::Prune { empty: true }), Next::Capture(_)), "{state:?}");
        }
        // Gone, whether a run removed the root or another process moved it out: nothing tells which, so it is reported
        // missing, never freed.
        for state in STATES {
            assert_eq!(next(state, Location::Nowhere), Next::Missing, "{state:?}");
        }
    }

    /// Once removal began the generation may be missing files, so no later capture may read an absent file as deleted.
    #[test]
    fn no_run_after_removal_began_infers_deletions() {
        for state in [State::Removing, State::RootRemoving] {
            for at in [Location::Slot, Location::Prune { empty: false }, Location::Prune { empty: true }] {
                assert!(!matches!(next(state, at), Next::Move(Capture::Whole) | Next::Capture(Capture::Whole)));
            }
        }
    }

    #[test]
    fn a_file_read_whole_and_settled_is_saved_with_its_ctime() {
        let s = stat(7, 2 * SECOND);
        assert_eq!(read(s, s, s), Captured::Saved { ctime: 2 * SECOND });
    }

    #[test]
    fn a_descriptor_that_is_not_the_entry_looked_at_is_left_unread() {
        assert_eq!(read(stat(7, SECOND), stat(8, SECOND), stat(8, SECOND)), Captured::Left(Left::Unreadable));
    }

    #[test]
    fn a_file_that_changed_during_its_read_is_left() {
        let s = stat(7, SECOND);
        assert_eq!(read(s, s, Stat { size: 5, ..s }), Captured::Left(Left::Unstable));
        assert_eq!(read(s, s, stat(7, 2 * SECOND)), Captured::Left(Left::Unstable));
    }

    /// A same-size write in the granule the read started in leaves the timestamps as they were, so the walk could not
    /// tell the file changed after it was saved.
    #[test]
    fn a_file_modified_within_a_granule_of_the_read_is_left() {
        let recent = stat(7, 9 * SECOND + 1);
        assert_eq!(read(recent, recent, recent), Captured::Left(Left::Racy));
        let edge = stat(7, 9 * SECOND);
        assert_eq!(read(edge, edge, edge), Captured::Saved { ctime: 9 * SECOND });
        let mtime_only = Stat { mtime: 10 * SECOND, ..stat(7, SECOND) };
        assert_eq!(read(mtime_only, mtime_only, mtime_only), Captured::Left(Left::Racy));
    }

    fn met(directory: bool, same_mount: bool, ctime: i128) -> Met {
        Met { directory, same_mount, ctime }
    }

    #[test]
    fn only_saved_unchanged_entries_on_the_same_mount_are_removed() {
        let saved = Some(Captured::Saved { ctime: 5 });
        assert_eq!(may_remove(met(false, true, 5), saved, Held::Saved), Ok(()));
        assert_eq!(may_remove(met(false, true, 6), saved, Held::Saved), Err(Left::ChangedAfterCapture));
        assert_eq!(may_remove(met(true, true, 6), saved, Held::Saved), Ok(()));
        assert_eq!(may_remove(met(false, false, 5), saved, Held::Saved), Err(Left::OtherMount));
        assert_eq!(may_remove(met(false, true, 5), None, Held::Saved), Err(Left::UnknownIdentity));
        assert_eq!(may_remove(met(false, true, 5), Some(Captured::Left(Left::Racy)), Held::Saved), Err(Left::Racy));
    }

    fn aside(recorded: Option<Aside<u8>>, unused: bool, content: Option<u8>) -> Free {
        let holding = if unused { Holding::Nobody } else { Holding::Someone };
        may_free(&AsideFound { recorded, holding, content })
    }

    /// A set-aside file goes only with its bytes, read while nobody else held it, equal to the bytes saved; changed
    /// bytes are saved first, and an entry no record names is saved and never freed.
    #[test]
    fn a_set_aside_file_is_freed_only_with_the_bytes_that_were_saved() {
        assert_eq!(aside(Some(Aside::Saved(1)), true, Some(1)), Free::Free);
        assert_eq!(aside(Some(Aside::Saved(1)), true, Some(2)), Free::BackUp, "written since it was set aside");
        assert_eq!(aside(Some(Aside::Saved(1)), false, Some(1)), Free::Keep(Left::InUse), "the bytes could still move");
        assert_eq!(aside(Some(Aside::Saved(1)), true, None), Free::Keep(Left::Unreadable));
        assert_eq!(aside(None, true, Some(1)), Free::BackUp, "no record names it");
        assert_eq!(aside(Some(Aside::BackedUp), true, Some(1)), Free::Keep(Left::UnknownIdentity), "never freed");
        assert_eq!(aside(Some(Aside::Cache), false, None), Free::Free, "a cache holds nothing saved");
        let unknown = AsideFound { recorded: Some(Aside::Saved(1)), holding: Holding::Unknown, content: Some(1) };
        assert_eq!(may_free(&unknown), Free::Keep(Left::HoldersUnknown), "an incomplete look frees nothing");
    }

    /// A sound read is not enough: a file goes only while the saved change or backup holds its bytes, or it is a
    /// cache's. A directory holds no bytes of its own.
    #[test]
    fn a_file_nothing_saved_holds_is_never_removed() {
        let saved = Some(Captured::Saved { ctime: 5 });
        assert_eq!(may_remove(met(false, true, 5), saved, Held::Nowhere), Err(Left::NotSaved));
        assert_eq!(may_remove(met(false, true, 5), saved, Held::Cache), Ok(()));
        assert_eq!(may_remove(met(true, true, 5), saved, Held::Nowhere), Ok(()));
    }
}
