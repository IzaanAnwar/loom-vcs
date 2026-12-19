//! Whether a retired generation is provably out of every process's reach, so its files may be unlinked.
//!
//! Each platform offers a different proof. A proof only ever frees: when the evidence is incomplete the answer is
//! `Unknown`, and the generation is kept. Seeing a holder (the veto) is a reason to keep and never a proof.
//!
//! Status: planned, design under review. Freeing retired generations, and the proofs it rests on, may be replaced by
//! freeing only when the copy's owner asks. Nothing on disk runs this yet: only the in-memory reference backend does.

use crate::lanes::ids::BootId;

/// Mounts whose root lies inside the generation, from every mount namespace.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Mounts {
    None,
    /// A mount exposes the generation, so a process can reach it with no descriptor at all.
    Held,
    /// A namespace could not be read.
    Unknown,
    /// The platform has no list of mounts per namespace. The residue is named in the plan's proof 4.
    NotListable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Evidence {
    /// Linux: a write lease taken on every file, held until every unlink finished.
    Lease { all_leased: bool, broken: bool, mounts: Mounts },
    /// The generation retired in another boot than the current one.
    Boot { retired: BootId, current: BootId, mounts: Mounts },
    /// Windows: the generation could be renamed, which fails while any file in it is open.
    RenameRefusal { renamed: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Proof {
    Free,
    Held(&'static str),
    Unknown(&'static str),
}

pub fn judge(evidence: Evidence) -> Proof {
    match evidence {
        Evidence::Lease { all_leased: false, .. } => Proof::Unknown("a file could not be leased"),
        Evidence::Lease { broken: true, .. } => Proof::Held("a lease was broken: a process opened a file"),
        Evidence::Lease { mounts, .. } => by_mounts(mounts),
        Evidence::Boot { retired, current, .. } if retired == current => Proof::Held("it retired in this boot"),
        Evidence::Boot { mounts, .. } => by_mounts(mounts),
        Evidence::RenameRefusal { renamed: false } => Proof::Held("a file in it is open"),
        Evidence::RenameRefusal { renamed: true } => Proof::Free,
    }
}

fn by_mounts(mounts: Mounts) -> Proof {
    match mounts {
        Mounts::None | Mounts::NotListable => Proof::Free,
        Mounts::Held => Proof::Held("a mount exposes it"),
        Mounts::Unknown => Proof::Unknown("a mount namespace could not be read"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const B1: BootId = BootId([1; 16]);
    const B2: BootId = BootId([2; 16]);

    #[test]
    fn a_boot_proof_needs_another_boot_and_no_mount_exposing_it() {
        let boot = |current, mounts| judge(Evidence::Boot { retired: B1, current, mounts });
        assert_eq!(boot(B2, Mounts::None), Proof::Free);
        assert_eq!(boot(B2, Mounts::NotListable), Proof::Free);
        assert!(matches!(boot(B1, Mounts::None), Proof::Held(_)));
        assert!(matches!(boot(B2, Mounts::Held), Proof::Held(_)));
        assert!(matches!(boot(B2, Mounts::Unknown), Proof::Unknown(_)));
    }

    #[test]
    fn a_lease_proof_needs_every_lease_unbroken_and_no_mount() {
        let lease = |all_leased, broken, mounts| judge(Evidence::Lease { all_leased, broken, mounts });
        assert_eq!(lease(true, false, Mounts::None), Proof::Free);
        assert!(matches!(lease(false, false, Mounts::None), Proof::Unknown(_)));
        assert!(matches!(lease(true, true, Mounts::None), Proof::Held(_)));
        assert!(matches!(lease(true, false, Mounts::Held), Proof::Held(_)));
        assert!(matches!(lease(true, false, Mounts::Unknown), Proof::Unknown(_)));
    }

    #[test]
    fn a_refused_rename_holds_it() {
        assert!(matches!(judge(Evidence::RenameRefusal { renamed: false }), Proof::Held(_)));
        assert_eq!(judge(Evidence::RenameRefusal { renamed: true }), Proof::Free);
    }
}
