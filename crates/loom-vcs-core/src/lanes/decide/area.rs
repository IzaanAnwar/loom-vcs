//! What loom may do with each entry of a copy's private area.
//!
//! Loom removes only its own unpublished builds, and only when it can show the entry is one: the build's number is in
//! the build log (appended and flushed before the directory is made), its identity is the logged one, and no lane
//! names it. Everything else that loom does not recognise is foreign: kept, captured and reported, never removed,
//! because a process holding an old path may have recreated it.

use std::collections::BTreeSet;

use crate::lanes::ids::GenId;

/// One entry of the area, as the backend listed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AreaEntry {
    /// `builds/<generation>`, with what the build log says of it.
    Build { generation: GenId, logged: Logged },
    /// `slots/<generation>`.
    Slot(GenId),
    /// `reclaim/<generation>`.
    Reclaim(GenId),
    /// The build log, the lock or the probe.
    Own,
    /// Anything else.
    Unknown,
}

/// What the build log says of a build directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Logged {
    /// The number is not in the log: loom never started this build.
    No,
    /// The log has the number and the directory's identity.
    SameIdentity,
    /// The log has the number but another identity: the directory was replaced.
    OtherIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Disposition {
    /// An unpublished build of loom's that no lane names.
    RemoveBuild,
    /// Loom's own, in use.
    Keep,
    /// Not loom's: keep, capture into a backup tree, record and report.
    Foreign,
}

/// The disposition of an entry. `named` holds every generation a lane names: live, pending or retired.
pub fn disposition(entry: AreaEntry, named: &BTreeSet<GenId>) -> Disposition {
    match entry {
        AreaEntry::Build { logged: Logged::No, .. } | AreaEntry::Unknown => Disposition::Foreign,
        AreaEntry::Build { generation, .. } if named.contains(&generation) => Disposition::Keep,
        AreaEntry::Build { logged: Logged::OtherIdentity, .. } => Disposition::Foreign,
        AreaEntry::Build { logged: Logged::SameIdentity, .. } => Disposition::RemoveBuild,
        AreaEntry::Slot(generation) | AreaEntry::Reclaim(generation) if named.contains(&generation) => {
            Disposition::Keep
        }
        AreaEntry::Slot(_) | AreaEntry::Reclaim(_) => Disposition::Foreign,
        AreaEntry::Own => Disposition::Keep,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(ids: &[u64]) -> BTreeSet<GenId> {
        ids.iter().map(|n| GenId(*n)).collect()
    }

    #[test]
    fn only_a_logged_build_with_its_identity_and_no_lane_naming_it_is_removed() {
        let build = |logged| AreaEntry::Build { generation: GenId(4), logged };
        assert_eq!(disposition(build(Logged::SameIdentity), &named(&[])), Disposition::RemoveBuild);
        assert_eq!(disposition(build(Logged::SameIdentity), &named(&[4])), Disposition::Keep);
        assert_eq!(disposition(build(Logged::OtherIdentity), &named(&[])), Disposition::Foreign);
        assert_eq!(disposition(build(Logged::No), &named(&[])), Disposition::Foreign);
        assert_eq!(disposition(build(Logged::No), &named(&[4])), Disposition::Foreign);
    }

    #[test]
    fn a_slot_or_reclaim_entry_no_lane_names_is_foreign() {
        for entry in [AreaEntry::Slot(GenId(2)), AreaEntry::Reclaim(GenId(2))] {
            assert_eq!(disposition(entry, &named(&[2])), Disposition::Keep);
            assert_eq!(disposition(entry, &named(&[3])), Disposition::Foreign);
        }
        assert_eq!(disposition(AreaEntry::Unknown, &named(&[])), Disposition::Foreign);
        assert_eq!(disposition(AreaEntry::Own, &named(&[])), Disposition::Keep);
    }

    #[test]
    fn nothing_but_a_build_is_ever_removed() {
        let entries = [AreaEntry::Slot(GenId(1)), AreaEntry::Reclaim(GenId(1)), AreaEntry::Own, AreaEntry::Unknown];
        for entry in entries {
            for set in [named(&[]), named(&[1])] {
                assert_ne!(disposition(entry, &set), Disposition::RemoveBuild, "{entry:?}");
            }
        }
    }
}
