//! What loom may do with each entry of a copy's private area.
//!
//! A generation is built in `slots/<generation>` under a number never used before, so no process can hold an old path
//! to it. Loom removes only its own unpublished builds, and only when it can show the entry is one: the number is in
//! the build log (appended and flushed before the directory is made), the identity is the logged one, and no lane
//! names the path. A generation that was ever published is named by its lane until its reclaim ends, so it is never
//! removed here; a pending record names its generation before the act, so a build about to be published is never
//! removed. A path the lane names is loom's only while it holds, by identity, a generation the lane names there.
//! Everything else loom does not recognise is foreign: kept, captured and reported, never removed, because a process
//! holding an old path may have recreated it.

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

/// What the copy's lane says of an entry's path, matched by identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Naming {
    /// No retired generation or pending publish names the path.
    Unnamed,
    /// The path is named, and the entry is a generation named there.
    Named,
    /// The path is named, but the entry is something else: what was named is elsewhere or gone.
    NamedOther,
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

/// The disposition of an entry, given what the lane names at its path.
pub fn disposition(entry: AreaEntry, naming: Naming) -> Disposition {
    match (entry, naming) {
        (AreaEntry::Own, _) => Disposition::Keep,
        (AreaEntry::Unknown, _) | (_, Naming::NamedOther) => Disposition::Foreign,
        (_, Naming::Named) => Disposition::Keep,
        (AreaEntry::Slot { logged: Logged::SameIdentity, .. }, Naming::Unnamed) => Disposition::RemoveBuild,
        (AreaEntry::Slot { .. } | AreaEntry::Reclaim(_), Naming::Unnamed) => Disposition::Foreign,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Naming; 3] = [Naming::Unnamed, Naming::Named, Naming::NamedOther];

    #[test]
    fn only_a_logged_build_with_its_identity_at_a_path_no_lane_names_is_removed() {
        let slot = |logged| AreaEntry::Slot { generation: GenId(2), logged };
        assert_eq!(disposition(slot(Logged::SameIdentity), Naming::Unnamed), Disposition::RemoveBuild);
        assert_eq!(disposition(slot(Logged::SameIdentity), Naming::Named), Disposition::Keep);
        assert_eq!(disposition(slot(Logged::OtherIdentity), Naming::Unnamed), Disposition::Foreign);
        assert_eq!(disposition(slot(Logged::No), Naming::Unnamed), Disposition::Foreign);
    }

    /// A named path hides nothing: whatever holds it in place of the named generation is foreign.
    #[test]
    fn an_entry_at_a_named_path_that_is_not_the_named_generation_is_foreign() {
        for logged in [Logged::No, Logged::SameIdentity, Logged::OtherIdentity] {
            let slot = AreaEntry::Slot { generation: GenId(2), logged };
            assert_eq!(disposition(slot, Naming::NamedOther), Disposition::Foreign, "{logged:?}");
        }
        assert_eq!(disposition(AreaEntry::Reclaim(GenId(2)), Naming::NamedOther), Disposition::Foreign);
        assert_eq!(disposition(AreaEntry::Reclaim(GenId(2)), Naming::Named), Disposition::Keep);
        assert_eq!(disposition(AreaEntry::Reclaim(GenId(2)), Naming::Unnamed), Disposition::Foreign);
    }

    #[test]
    fn nothing_but_a_slot_is_ever_removed() {
        for entry in [AreaEntry::Reclaim(GenId(1)), AreaEntry::Own, AreaEntry::Unknown] {
            for naming in ALL {
                assert_ne!(disposition(entry, naming), Disposition::RemoveBuild, "{entry:?} {naming:?}");
            }
        }
        assert_eq!(disposition(AreaEntry::Unknown, Naming::Unnamed), Disposition::Foreign);
        assert_eq!(disposition(AreaEntry::Own, Naming::Unnamed), Disposition::Keep);
    }
}
