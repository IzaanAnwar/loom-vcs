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

#[test]
fn every_row_of_the_table_is_decided_as_written() {
    use Found::{Absent, Foreign, Next, Prior};
    use Obstruction::{ForeignAtName, ForeignInSlot, RootMissing};
    use PendingKind::{Archive, Create, Update};
    let rows = [
        (Create, Next, Absent, Recovery::Finish(None)),
        (Create, Absent, Next, Recovery::PublishAgain),
        (Create, Foreign, Next, Recovery::RetireNext(ForeignAtName)),
        (Create, Absent, Absent, Recovery::Refuse(RootMissing)),
        (Create, Foreign, Absent, Recovery::Refuse(RootMissing)),
        (Update, Next, Prior, Recovery::Finish(None)),
        (Update, Prior, Next, Recovery::PublishAgain),
        (Update, Next, Foreign, Recovery::SwapBackThenRetireNext(ForeignInSlot)),
        (Update, Foreign, Next, Recovery::RetireNext(ForeignAtName)),
        (Update, Absent, Next, Recovery::RetireNext(RootMissing)),
        (Update, Absent, Prior, Recovery::Finish(Some(RootMissing))),
        (Update, Foreign, Prior, Recovery::Finish(Some(ForeignAtName))),
        (Archive, Absent, Prior, Recovery::Finish(None)),
        (Archive, Prior, Absent, Recovery::RenameAgain),
        (Archive, Absent, Foreign, Recovery::RenameForeignBack),
        (Archive, Foreign, Prior, Recovery::Finish(Some(ForeignAtName))),
        (Archive, Foreign, Absent, Recovery::Refuse(ForeignAtName)),
        (Archive, Prior, Foreign, Recovery::Refuse(ForeignInSlot)),
        (Create, Next, Foreign, Recovery::Finish(Some(ForeignInSlot))),
        (Create, Foreign, Foreign, Recovery::Refuse(ForeignAtName)),
        (Update, Foreign, Foreign, Recovery::Refuse(ForeignAtName)),
        (Archive, Foreign, Foreign, Recovery::Refuse(ForeignAtName)),
        (Create, Absent, Foreign, Recovery::DropNext),
        (Update, Prior, Absent, Recovery::DropNext),
        (Update, Prior, Foreign, Recovery::DropNext),
        (Update, Absent, Absent, Recovery::Refuse(RootMissing)),
        (Update, Absent, Foreign, Recovery::Refuse(RootMissing)),
        (Archive, Absent, Absent, Recovery::Refuse(RootMissing)),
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

/// An act moves what is at the name. Moving something loom did not make would break "an entry loom did not make is
/// never written or removed", so no row that acts on the name may see a foreign entry there.
#[test]
fn no_row_moves_a_foreign_entry_at_the_name() {
    for (kind, found) in every_evidence() {
        let moves_name = matches!(
            decide(kind, found),
            Recovery::PublishAgain | Recovery::SwapBackThenRetireNext(_) | Recovery::RenameAgain
        );
        assert!(!(moves_name && found.at_name == Found::Foreign), "{kind:?} {found:?}");
    }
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
