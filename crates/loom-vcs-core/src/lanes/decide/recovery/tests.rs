use super::*;

const KINDS: [PendingKind; 3] = [PendingKind::Create, PendingKind::Update, PendingKind::Archive];
const FOUND: [Found; 4] = [Found::Absent, Found::Next, Found::Prior, Found::Foreign];

fn every_evidence() -> impl Iterator<Item = (PendingKind, Evidence)> {
    KINDS.into_iter().flat_map(|kind| {
        FOUND.into_iter().flat_map(move |at_name| {
            FOUND.into_iter().flat_map(move |in_slot| std::iter::once((kind, Evidence { at_name, in_slot })))
        })
    })
}

fn at(kind: PendingKind, at_name: Found, in_slot: Found) -> Recovery {
    decide(kind, Evidence { at_name, in_slot })
}

/// What an act leaves at the name and in the slot, as the backend's acts do: an exchange swaps the two entries, and a
/// rename that never replaces moves one entry onto an empty place. `None` for a row that ends without an act.
fn after_act(kind: PendingKind, found: Evidence) -> Option<Evidence> {
    let Evidence { at_name, in_slot } = found;
    let swapped = Evidence { at_name: in_slot, in_slot: at_name };
    match decide(kind, found) {
        Recovery::PublishAgain if kind == PendingKind::Update => Some(swapped),
        Recovery::SwapBackThenRetireNext(_) => Some(swapped),
        Recovery::PublishAgain | Recovery::RenameForeignBack => {
            assert_eq!(at_name, Found::Absent, "{kind:?} {found:?}: a rename onto an occupied name");
            Some(Evidence { at_name: in_slot, in_slot: Found::Absent })
        }
        Recovery::RenameAgain => {
            assert_eq!(in_slot, Found::Absent, "{kind:?} {found:?}: a rename onto an occupied slot");
            Some(Evidence { at_name: Found::Absent, in_slot: at_name })
        }
        Recovery::Finish(_) | Recovery::RetireNext(_) | Recovery::DropNext | Recovery::Refuse(_) => None,
    }
}

/// From every row, acting as the row says and deciding again from what the act left reaches a row that ends the
/// record within two acts, and never comes back to a row it left: with no other process acting, recovery ends.
#[test]
fn every_row_ends_the_record_within_two_acts() {
    for (kind, found) in every_evidence() {
        let mut seen = vec![found];
        while let Some(next) = after_act(kind, *seen.last().expect("never empty")) {
            assert!(!seen.contains(&next), "{kind:?}: {seen:?} comes back to {next:?}");
            seen.push(next);
        }
        assert!(seen.len() <= 3, "{kind:?}: {seen:?}");
    }
}

/// An act never moves an entry loom did not make off the name, and moves one out of the slot only to the name. That is
/// where loom's own exchange took it from when the name was taken before the act; a replacement of the slot after the
/// act leaves the same evidence, and then the entry goes to the name, where its maker sees it.
#[test]
fn an_act_moves_a_foreign_entry_only_back_to_the_name() {
    for (kind, found) in every_evidence() {
        let Some(after) = after_act(kind, found) else { continue };
        if found.at_name == Found::Foreign || found.in_slot == Found::Foreign {
            assert_eq!(after.at_name, Found::Foreign, "{kind:?} {found:?} left {after:?}");
        }
    }
}

/// Rows the properties do not judge: how each ends. A build found in neither place is built again for a create and
/// dropped for an update whose live generation is still at the name; a build that never became live retires; with
/// nothing of loom's left at the name, recovery reports what it found and moves nothing.
#[test]
fn rows_that_end_without_an_act_end_as_written() {
    use Found::{Absent, Foreign, Next, Prior};
    use Obstruction::{ForeignAtName, RootMissing};
    use PendingKind::{Create, Update};
    let rows = [
        (Create, Absent, Absent, Recovery::DropNext),
        (Create, Absent, Foreign, Recovery::DropNext),
        (Update, Prior, Absent, Recovery::DropNext),
        (Update, Prior, Foreign, Recovery::DropNext),
        (Update, Foreign, Next, Recovery::RetireNext(ForeignAtName)),
        (Update, Absent, Next, Recovery::RetireNext(RootMissing)),
        (Update, Absent, Absent, Recovery::Refuse(RootMissing)),
        (Update, Foreign, Foreign, Recovery::Refuse(ForeignAtName)),
    ];
    for (kind, at_name, in_slot, expected) in rows {
        assert_eq!(at(kind, at_name, in_slot), expected, "{kind:?} {at_name:?} {in_slot:?}");
    }
}

#[test]
fn an_unrecognised_combination_is_refused_with_no_act() {
    assert_eq!(at(PendingKind::Update, Found::Next, Found::Next), Recovery::Refuse(Obstruction::Unrecognised));
    assert_eq!(at(PendingKind::Create, Found::Prior, Found::Next), Recovery::Refuse(Obstruction::Unrecognised));
    assert_eq!(at(PendingKind::Archive, Found::Next, Found::Prior), Recovery::Refuse(Obstruction::Unrecognised));
}

/// A publish finishes only when the generation the lane will call live is where the lane will say it is.
#[test]
fn a_clean_finish_needs_the_expected_generation_at_the_name() {
    for (kind, found) in every_evidence() {
        if decide(kind, found) == Recovery::Finish(None) {
            let expected = if kind == PendingKind::Archive { Found::Absent } else { Found::Next };
            assert_eq!(found.at_name, expected, "{kind:?} {found:?}");
        }
    }
}
