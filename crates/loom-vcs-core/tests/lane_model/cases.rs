//! What the model checks and the replays share: the publish model's full bounds, the journal model's bounds, examples
//! and guards, and the searches both run.

use std::collections::BTreeSet;

use stateright::{Checker, HasDiscoveries, Model as _, Path};

use crate::journal::{JournalModel, Left, Mode as JournalMode, Weakening as JournalWeakening};
use crate::publish::{Action, PublishModel, Scenario, Weakening, World};

/// Kills and power cuts per run. Two cover a cut during the recovery of an earlier cut.
pub const FAULTS: u8 = 2;

/// Kills, power cuts, two taken names, a plant, a save to the change and a write, in every order.
pub const FULL: PublishModel = PublishModel {
    scenario: Scenario::Update,
    weakening: Weakening::None,
    faults: FAULTS,
    takes: 2,
    plants: 1,
    replaces: 0,
    moves: 1,
    writes: 1,
    swaps: 0,
    abandon: false,
    cuts: true,
};

/// The path the checker finds first to `property`. One thread, so the path is the same on every run: a replay expects
/// the engine to part from it at a named step. The search stops at the first find, so a property a removed guard breaks
/// early costs that much, not the whole state space.
pub fn path_to(model: PublishModel, property: &'static str) -> Path<World, Action> {
    let found = measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).spawn_bfs().join()
    });
    found.discovery(property).unwrap_or_else(|| panic!("{property:?} not reached in {model:?}"))
}

/// Runs a checker and prints how many states it explored and how long that took, the measure its bounds are set by.
pub fn measured<M: stateright::Model, C: Checker<M>>(name: &str, run: impl FnOnce() -> C) -> C {
    let started = std::time::Instant::now();
    let checker = run();
    println!("{name}: {} states in {:.1?}", checker.unique_state_count(), started.elapsed());
    checker
}

/// Writes and their hooks, whole, torn or giving up; a create run again; three removals of the journal, its token or
/// its directory; a power cut; two saves that may overlap and a killed save; in every order.
pub const JOURNAL_LEFT: Left =
    Left { writes: 3, tears: 1, fails: 1, deletions: 3, cuts: 1, kills: 1, saves: 2, creates: 1 };
pub const JOURNAL: [JournalModel; 2] = [
    JournalModel { mode: JournalMode::NamedBoot, weakening: JournalWeakening::None, left: JOURNAL_LEFT },
    JournalModel { mode: JournalMode::Durable, weakening: JournalWeakening::None, left: JOURNAL_LEFT },
];
/// What the checker must reach, and where the boot is named or not.
pub const JOURNAL_EXAMPLES: [(&str, &[JournalMode]); 8] = [
    ("an append between a save's read and its clear", &[JournalMode::NamedBoot, JournalMode::Durable]),
    ("a tear after a save's read", &[JournalMode::NamedBoot, JournalMode::Durable]),
    ("trust taken while a save runs", &[JournalMode::NamedBoot, JournalMode::Durable]),
    ("a directory lost during a save", &[JournalMode::NamedBoot, JournalMode::Durable]),
    ("a save reads while another is left to clear", &[JournalMode::NamedBoot, JournalMode::Durable]),
    ("a directory lost while a hook holds it", &[JournalMode::NamedBoot, JournalMode::Durable]),
    ("a token for another journal", &[JournalMode::NamedBoot, JournalMode::Durable]),
    ("a power cut brings back an older journal", &[JournalMode::NamedBoot]),
];
/// Each guard of the file journal, and where the boot is named or not the checker breaks the property without it.
pub const JOURNAL_WEAKENINGS: [(JournalWeakening, JournalMode); 15] = [
    (JournalWeakening::DedupAtAppend, JournalMode::NamedBoot),
    (JournalWeakening::ClearRepairs, JournalMode::NamedBoot),
    (JournalWeakening::NoJournalId, JournalMode::NamedBoot),
    (JournalWeakening::NoBootCheck, JournalMode::NamedBoot),
    (JournalWeakening::RemakeOnMissing, JournalMode::NamedBoot),
    (JournalWeakening::ClearMakesToken, JournalMode::NamedBoot),
    (JournalWeakening::HookMakesToken, JournalMode::NamedBoot),
    (JournalWeakening::ResetAfterWalk, JournalMode::NamedBoot),
    (JournalWeakening::TokenIgnored, JournalMode::NamedBoot),
    (JournalWeakening::AppendRepairsUntrusted, JournalMode::NamedBoot),
    (JournalWeakening::CreateRemakesToken, JournalMode::NamedBoot),
    (JournalWeakening::HookCachesDir, JournalMode::NamedBoot),
    (JournalWeakening::HookErrorIsGone, JournalMode::NamedBoot),
    (JournalWeakening::TokenWithoutId, JournalMode::Durable),
    (JournalWeakening::UntrustedLeftAsIs, JournalMode::Durable),
];
pub const OWED: &str = "every owed edit stays covered";

pub fn journal_model(mode: JournalMode) -> JournalModel {
    JOURNAL.into_iter().find(|model| model.mode == mode).expect("a model for each mode")
}

/// The path the checker finds first to `property` in the journal model, on one thread so it is the same every run.
pub fn journal_path_to(
    model: JournalModel,
    property: &'static str,
) -> Vec<(crate::journal::World, Option<crate::journal::Action>)> {
    let found = measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).spawn_bfs().join()
    });
    found.discovery(property).unwrap_or_else(|| panic!("{property:?} not reached in {model:?}")).into_vec()
}
