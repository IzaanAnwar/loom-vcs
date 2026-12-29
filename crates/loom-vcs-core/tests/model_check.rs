//! Model checks of the lane protocol. Each model is its own copy of the protocol's steps, deciding with the library's
//! `decide` functions, and explores every interleaving of those steps with kills, power cuts and the outside world. The
//! full protocol must hold every property; each weakened protocol, with one guard removed, must break one, which shows
//! the guard is needed.
//!
//! The checks are pure logic and give the same answer on every system, so they run once: CI runs this target on Linux,
//! optimised, and prints each model's size and time. `lane_model` replays the models' paths on the engine and on real
//! files, on every system.

#[path = "lane_model/cases.rs"]
mod cases;
// The models' replays run from `lane_model`; here only the models run, so what only a replay uses is unused.
#[path = "lane_model/divergence.rs"]
#[allow(dead_code)]
mod divergence;
#[path = "lanes_engine/fixture.rs"]
#[allow(dead_code)]
mod fixture;
#[path = "lane_model/journal.rs"]
#[allow(dead_code)]
mod journal;
#[path = "lane_model/ns.rs"]
#[allow(dead_code)]
mod ns;
#[path = "lane_model/progress.rs"]
mod progress;
#[path = "lane_model/prune/mod.rs"]
#[allow(dead_code)]
mod prune;
#[path = "lane_model/publish/mod.rs"]
#[allow(dead_code)]
mod publish;

use std::collections::BTreeSet;

use stateright::{Checker, Expectation, HasDiscoveries, Model as _};

use self::cases::{
    FAULTS, FULL, JOURNAL, JOURNAL_EXAMPLES, JOURNAL_WEAKENINGS, OWED, journal_model, journal_path_to, measured,
    path_to,
};
use self::journal::{JournalModel, Mode as JournalMode, Weakening as JournalWeakening};
use self::progress::ProgressModel;
use self::prune::{PruneModel, Scenario as PruneScenario, Weakening as PruneWeakening};
use self::publish::{PublishModel, Scenario, Weakening};

const SCENARIOS: [Scenario; 4] = [Scenario::Create, Scenario::Update, Scenario::Archive, Scenario::Save];

fn check(model: PublishModel) -> impl Checker<PublishModel> {
    measured(&format!("{model:?}"), || model.checker().threads(2).spawn_bfs().join())
}

/// Every safety property of `model` holds, and the checker reached each of `examples`.
fn holds(model: PublishModel, examples: &[&str]) {
    let checker = check(model);
    for property in model.properties() {
        match property.expectation {
            Expectation::Always => checker.assert_no_discovery(property.name),
            Expectation::Sometimes => assert!(
                !examples.contains(&property.name) || checker.discovery(property.name).is_some(),
                "{:?} not reached in {model:?}",
                property.name
            ),
            Expectation::Eventually => unreachable!("the publish model states no liveness property"),
        }
    }
}

#[test]
fn the_publish_protocol_holds_through_kills_power_cuts_and_foreign_entries() {
    for scenario in SCENARIOS {
        let model = PublishModel { scenario, weakening: Weakening::None, ..FULL };
        holds(model, &["recovers from a fault", "obstructed by a taken name"]);
    }
}

/// An archive of a copy whose create never published ends archived from each state the create can leave, with the
/// name free of loom's generations and every foreign entry where its maker put it. An entry planted in the slot the
/// create's rename left is a finding, and the archive still closes the copy.
#[test]
fn an_archive_closes_a_copy_whose_create_never_published() {
    let model = PublishModel { scenario: Scenario::ArchiveReserved, ..FULL };
    holds(model, &["recovers from a fault", "a reserved copy archived", "a finding, then the operation"]);
}

/// What stops a copy, a person may abandon: nothing loom did not make is moved or freed, no generation of loom's is
/// left where no prune frees it, and every byte written stays where a capture finds it.
#[test]
fn a_copy_a_person_abandons_keeps_every_foreign_entry_and_every_write() {
    for scenario in SCENARIOS {
        holds(PublishModel { scenario, abandon: true, faults: 1, ..FULL }, &["abandoned"]);
    }
}

/// Bounds the full model cannot afford, each in a model of its own with the outside world cut to what reaches it.
#[test]
fn the_publish_protocol_holds_at_the_bounds_of_each_case() {
    let quiet = PublishModel {
        scenario: Scenario::Update,
        weakening: Weakening::None,
        faults: 0,
        takes: 0,
        plants: 0,
        replaces: 0,
        moves: 0,
        writes: 0,
        swaps: 0,
        abandon: false,
        cuts: true,
    };
    let cases = [
        (PublishModel { moves: 3, faults: 1, ..quiet }, "three rebuilds"),
        (PublishModel { plants: 3, ..quiet }, "three collisions"),
        (PublishModel { scenario: Scenario::Create, plants: 3, ..quiet }, "three collisions"),
        (PublishModel { writes: 2, moves: 1, faults: 1, ..quiet }, "a write in both windows"),
        (PublishModel { replaces: 1, writes: 1, faults: 1, ..quiet }, "a build replaced before the act"),
        (
            PublishModel { scenario: Scenario::SaveOverPending, writes: 1, moves: 1, faults: 1, ..quiet },
            "a save meets a pending publish",
        ),
        (PublishModel { swaps: 2, writes: 1, faults: 1, ..quiet }, "contended"),
    ];
    // One act of the outside world, which a person can clear; three plants, cleared too, are the collisions above.
    let cleared = SCENARIOS.into_iter().flat_map(|scenario| {
        let one = PublishModel { scenario, faults: FAULTS, moves: 1, writes: 1, ..quiet };
        [
            (PublishModel { takes: 1, ..one }, "obstructed by the outside world"),
            (PublishModel { plants: 1, ..one }, "recovers from a fault"),
        ]
    });
    for (model, example) in cases.into_iter().chain(cleared) {
        holds(model, &[example]);
    }
}

#[test]
fn each_publish_guard_removed_gives_a_counterexample() {
    let cases = [
        (Weakening::NoBuildFence, Scenario::Update, "honest"),
        (Weakening::NoBuildFence, Scenario::Create, "honest"),
        (Weakening::PendingAfterAct, Scenario::Update, "settles"),
        (Weakening::PendingAfterAct, Scenario::Create, "settles"),
        (Weakening::PendingAfterAct, Scenario::Archive, "settles"),
        (Weakening::NoFlushBeforeObserve, Scenario::Update, "settles"),
        (Weakening::NoFlushBeforeObserve, Scenario::Archive, "settles"),
        (Weakening::NoIdentityCheck, Scenario::Update, "settles"),
        (Weakening::NoIdentityCheck, Scenario::Archive, "settles"),
        (Weakening::NoNamedBuildRule, Scenario::Update, "one role"),
        (Weakening::NoBuildLog, Scenario::Update, "foreign kept"),
        (Weakening::NoAbandonFence, Scenario::Update, "retired in place"),
        (Weakening::NoTargetCheck, Scenario::Update, "settles"),
        (Weakening::NoTargetCheck, Scenario::Create, "settles"),
        (Weakening::FindingsStop, Scenario::Update, "settles"),
    ];
    for (weakening, scenario, property) in cases {
        path_to(PublishModel { scenario, weakening, ..FULL }, property);
    }
    // An outside act excuses only what the run saw of it: a name taken before the run's last look, which the check
    // the weakening removes would have seen, never excuses a lane that settled with another entry at its name.
    let taken_before_the_look =
        PublishModel { weakening: Weakening::NoIdentityCheck, faults: 0, plants: 0, takes: 1, cuts: false, ..FULL };
    path_to(taken_before_the_look, "settles");
}

#[test]
fn the_publisher_lock_bounds_lost_compares() {
    ProgressModel { with_lock: true }.checker().spawn_bfs().join().assert_properties();
    let unlocked = ProgressModel { with_lock: false }.checker().spawn_bfs().join();
    assert!(unlocked.discovery("bounded retries").is_some());
}

const PRUNE_SCENARIOS: [PruneScenario; 4] =
    [PruneScenario::Names, PruneScenario::Writes, PruneScenario::Cut, PruneScenario::Unreadable];

fn prune(scenario: PruneScenario, weakening: PruneWeakening) -> impl Checker<PruneModel> {
    let model = PruneModel { scenario, weakening, replay: false };
    measured(&format!("{model:?}"), || model.checker().threads(2).spawn_bfs().join())
}

fn prune_until(scenario: PruneScenario, weakening: PruneWeakening, property: &'static str) -> impl Checker<PruneModel> {
    let model = PruneModel { scenario, weakening, replay: false };
    measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).threads(2).spawn_bfs().join()
    })
}

#[test]
fn a_prune_saves_before_it_removes_and_resumes_from_any_cut() {
    for scenario in PRUNE_SCENARIOS {
        prune(scenario, PruneWeakening::None).assert_properties();
    }
}

#[test]
fn each_prune_guard_removed_gives_a_counterexample() {
    use PruneScenario::{Names, Writes};
    let cases = [
        (PruneWeakening::IdentityFromStat, Names, "nothing lost"),
        (PruneWeakening::NoReadCheck, Writes, "nothing lost"),
        (PruneWeakening::NoRacyRule, Writes, "nothing lost"),
        (PruneWeakening::NoCtimeCheck, Writes, "nothing lost"),
        (PruneWeakening::NoCaptureSet, Names, "nothing lost"),
        (PruneWeakening::NoContainment, Names, "contained"),
        (PruneWeakening::NoMoveCheck, Names, "foreign put back"),
        (PruneWeakening::NoMoveBack, Names, "foreign put back"),
        (PruneWeakening::NoHeldCheck, Writes, "nothing lost"),
        (PruneWeakening::NoMoveFence, Names, "record outlives generation"),
        (PruneWeakening::NoRootFence, Names, "record outlives generation"),
        (PruneWeakening::WholeAfterRemovalBegan, Writes, "no false deletion"),
        (PruneWeakening::LaneCaptureIgnoresState, Writes, "no false deletion"),
        (PruneWeakening::NoLaneSaveCheck, Writes, "no false deletion"),
        (PruneWeakening::NoCommitCheck, Writes, "no capture undone"),
    ];
    for (weakening, scenario, property) in cases {
        let checker = prune_until(scenario, weakening, property);
        assert!(checker.discovery(property).is_some(), "{weakening:?} in {scenario:?} kept {property:?}");
    }
}

/// "stranded kept" can fail: a run that clears the prune area of entries no record names breaks it. This adds a
/// behaviour rather than removing a guard. The guards that keep stranded entries (Locate finding a generation by
/// identity, and RemoveRoot's fresh names and emptiness check) cannot be weakened into a counterexample in these
/// scenarios; the engine test `something_else_a_stopped_run_moved_is_reported_by_the_next_run_and_never_touched` is
/// their proof.
#[test]
fn stranded_kept_is_live() {
    let checker = prune_until(PruneScenario::Names, PruneWeakening::ClearsPruneArea, "stranded kept");
    assert!(checker.discovery("stranded kept").is_some(), "clearing the prune area kept every stranded entry");
}

/// The walk's check of what the commit saved is a guard of its own: under a backup that misses a carried file, that
/// file is left as not saved and nothing is lost.
#[test]
fn a_file_a_backup_missed_is_left_and_nothing_is_lost() {
    let checker = prune(PruneScenario::Writes, PruneWeakening::CarriedNotBackedUp);
    assert!(checker.discovery("nothing lost").is_none(), "a file nothing saved holds was removed");
    assert!(checker.discovery("not saved left").is_some(), "the walk never met a file the backup missed");
}

/// In every state, each edit whose hook returned is named by what a save would read now or by a running save.
#[test]
fn every_edit_a_hook_returned_from_stays_covered_in_every_state() {
    // The largest model here: every core the runner has.
    let threads = std::thread::available_parallelism().map_or(2, usize::from);
    for model in JOURNAL {
        let checker = measured(&format!("{model:?}"), || model.checker().threads(threads).spawn_bfs().join());
        checker.assert_no_discovery(OWED);
        for (example, modes) in JOURNAL_EXAMPLES {
            if modes.contains(&model.mode) {
                assert!(checker.discovery(example).is_some(), "{example:?} not reached in {:?}", model.mode);
            }
        }
    }
}

/// Guards of the file journal its replay cannot tell apart: the replay brings back what the model says a power cut
/// may, whatever the file journal flushed.
const JOURNAL_FLUSH_WEAKENINGS: [(JournalWeakening, JournalMode); 1] =
    [(JournalWeakening::AppendSkipsDirFlush, JournalMode::Durable)];

/// Each guard of the file journal is needed: without it an edit whose hook returned is lost to every save.
#[test]
fn each_journal_guard_is_needed() {
    for (weakening, mode) in JOURNAL_WEAKENINGS.into_iter().chain(JOURNAL_FLUSH_WEAKENINGS) {
        journal_path_to(JournalModel { weakening, ..journal_model(mode) }, OWED);
    }
}
