//! What loom may do with each entry of a copy's private area.
//!
//! A generation is built in `slots/<generation>` under a number never used before, so no process can hold an old path
//! to it. Loom removes only its own unpublished builds, and only when it can show the entry is one: the number is in
//! the build log (appended and flushed before the directory is made), the identity is the logged one, and no lane
//! names it. A generation that was ever published is named by its lane until its reclaim ends, so it is never removed
//! here; a pending record names its generation before the act, so a build about to be published is never removed.
//! Everything else loom does not recognise is foreign: kept, captured and reported, never removed, because a process
//! holding an old path may have recreated it.

use std::collections::BTreeSet;

use crate::lanes::ids::GenId;

/// One entry of the area, as the backend listed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AreaEntry {
    /// `slots/<generation>`, with what the build log says of it.
    Slot { generation: GenId, logged: Logged },
    /// `reclaim/<generation>`.
    Reclaim(GenId),
    /// The build log, the lock or the probe.
    Own,
    /// Anything else.
    Unknown,
}

/// What the build log says of a slot directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Logged {
    /// The number is not in the log: loom never started a build there.
    No,
    /// The log has the number and the directory's identity.
    SameIdentity,
    /// The log has the number but another identity: the directory was replaced.
    OtherIdentity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Disposition {
    /// A build of loom's that no lane names: never published, and never about to be.
    RemoveBuild,
    /// Loom's own, in use.
    Keep,
    /// Not loom's: keep, capture into a backup tree, record and report.
    Foreign,
}

/// What a copy's lane names in its area.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Named {
    /// Slots in use: each retired generation's slot, and the slot a pending publish builds in or archives into.
    pub slots: BTreeSet<GenId>,
    /// Retired generations, whose reclaim may have moved them to `reclaim/<generation>`.
    pub retired: BTreeSet<GenId>,
}

/// The disposition of an entry.
pub fn disposition(entry: AreaEntry, named: &Named) -> Disposition {
    match entry {
        AreaEntry::Slot { generation, logged } => slot_disposition(generation, logged, &named.slots),
        AreaEntry::Reclaim(generation) if named.retired.contains(&generation) => Disposition::Keep,
        AreaEntry::Reclaim(_) | AreaEntry::Unknown => Disposition::Foreign,
        AreaEntry::Own => Disposition::Keep,
    }
}

fn slot_disposition(generation: GenId, logged: Logged, named: &BTreeSet<GenId>) -> Disposition {
    match logged {
        Logged::No => Disposition::Foreign,
        _ if named.contains(&generation) => Disposition::Keep,
        Logged::OtherIdentity => Disposition::Foreign,
        Logged::SameIdentity => Disposition::RemoveBuild,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(ids: &[u64]) -> Named {
        let ids: BTreeSet<GenId> = ids.iter().map(|n| GenId(*n)).collect();
        Named { slots: ids.clone(), retired: ids }
    }

    #[test]
    fn only_a_logged_build_with_its_identity_and_no_lane_naming_it_is_removed() {
        let slot = |logged| AreaEntry::Slot { generation: GenId(2), logged };
        assert_eq!(disposition(slot(Logged::SameIdentity), &named(&[])), Disposition::RemoveBuild);
        assert_eq!(disposition(slot(Logged::SameIdentity), &named(&[2])), Disposition::Keep);
        assert_eq!(disposition(slot(Logged::OtherIdentity), &named(&[])), Disposition::Foreign);
        assert_eq!(disposition(slot(Logged::No), &named(&[])), Disposition::Foreign);
    }

    #[test]
    fn a_reclaim_entry_no_lane_names_is_foreign() {
        assert_eq!(disposition(AreaEntry::Reclaim(GenId(2)), &named(&[2])), Disposition::Keep);
        assert_eq!(disposition(AreaEntry::Reclaim(GenId(2)), &named(&[3])), Disposition::Foreign);
        assert_eq!(disposition(AreaEntry::Unknown, &named(&[])), Disposition::Foreign);
        assert_eq!(disposition(AreaEntry::Own, &named(&[])), Disposition::Keep);
    }

    #[test]
    fn nothing_but_a_slot_is_ever_removed() {
        let entries = [AreaEntry::Reclaim(GenId(1)), AreaEntry::Own, AreaEntry::Unknown];
        for entry in entries {
            for set in [named(&[]), named(&[1])] {
                assert_ne!(disposition(entry, &set), Disposition::RemoveBuild, "{entry:?}");
            }
        }
    }
}
