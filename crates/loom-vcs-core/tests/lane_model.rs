//! Model checks of the lane protocol. Each model is its own copy of the protocol's steps, deciding with the library's
//! `decide` functions, and explores every interleaving of those steps with kills, power cuts and the outside world. The
//! full protocol must hold every property; each weakened protocol, with one guard removed, must break one, which shows
//! the guard is needed. Example paths are replayed on the engine, so the copy is held to the code at those paths; run
//! control the replays do not reach is covered by the engine's own tests.

#[path = "lane_model/divergence.rs"]
mod divergence;
#[path = "lanes_engine/fixture.rs"]
#[allow(dead_code)]
mod fixture;
#[path = "lane_model/journal.rs"]
mod journal;
#[path = "lane_model/ns.rs"]
mod ns;
#[path = "lane_model/progress.rs"]
mod progress;
#[path = "lane_model/prune/mod.rs"]
mod prune;
#[path = "lane_model/publish/mod.rs"]
mod publish;

use std::collections::BTreeSet;

use loom_vcs_core::lanes::engine::{PruneStep, Step as EngineStep};
use stateright::{Checker, Expectation, HasDiscoveries, Model as _, Path};

use self::fixture::TestHistory;
use self::journal::{JournalModel, Left, Mode as JournalMode, Weakening as JournalWeakening};
use self::progress::ProgressModel;
use self::prune::{PruneModel, Scenario as PruneScenario, Weakening as PruneWeakening};
use self::publish::{Action, PublishModel, Scenario, Weakening, World};

const SCENARIOS: [Scenario; 4] = [Scenario::Create, Scenario::Update, Scenario::Archive, Scenario::Save];
/// Kills and power cuts per run. Two cover a cut during the recovery of an earlier cut.
const FAULTS: u8 = 2;

/// Kills, power cuts, two taken names, a plant, a save to the change and a write, in every order.
const FULL: PublishModel = PublishModel {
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

fn check(model: PublishModel) -> impl Checker<PublishModel> {
    measured(&format!("{model:?}"), || model.checker().threads(2).spawn_bfs().join())
}

/// The path the checker finds first to `property`. One thread, so the path is the same on every run: a replay expects
/// the engine to part from it at a named step. The search stops at the first find, so a property a removed guard breaks
/// early costs that much, not the whole state space.
fn path_to(model: PublishModel, property: &'static str) -> Path<World, Action> {
    let found = measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).spawn_bfs().join()
    });
    found.discovery(property).unwrap_or_else(|| panic!("{property:?} not reached in {model:?}"))
}

/// Runs a checker and prints how many states it explored and how long that took, the measure its bounds are set by.
fn measured<M: stateright::Model, C: Checker<M>>(name: &str, run: impl FnOnce() -> C) -> C {
    let started = std::time::Instant::now();
    let checker = run();
    println!("{name}: {} states in {:.1?}", checker.unique_state_count(), started.elapsed());
    checker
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

/// The path to each example, from models whose faults are kills only, run again through the engine: the model and
/// the engine agree on the lane record and the area after every step.
fn the_engine_follows_the_model_on_each_example<H: TestHistory>() {
    let quiet = PublishModel { faults: 0, takes: 0, plants: 0, replaces: 0, moves: 0, writes: 0, cuts: false, ..FULL };
    let cases = [
        (PublishModel { faults: 1, takes: 1, writes: 1, moves: 1, ..quiet }, "recovers from a fault"),
        (PublishModel { takes: 1, ..quiet }, "obstructed by a taken name"),
        (PublishModel { moves: 3, ..quiet }, "three rebuilds"),
        (PublishModel { plants: 3, ..quiet }, "three collisions"),
        (PublishModel { scenario: Scenario::Create, plants: 3, ..quiet }, "three collisions"),
        (PublishModel { writes: 2, moves: 1, ..quiet }, "a write in both windows"),
        (PublishModel { replaces: 1, ..quiet }, "a build replaced before the act"),
        (
            PublishModel { scenario: Scenario::Archive, faults: 1, takes: 1, plants: 1, ..quiet },
            "recovers from a fault",
        ),
        (PublishModel { scenario: Scenario::Create, faults: 1, plants: 1, ..quiet }, "recovers from a fault"),
        (PublishModel { scenario: Scenario::Save, faults: 1, writes: 1, moves: 1, ..quiet }, "recovers from a fault"),
        (PublishModel { scenario: Scenario::Save, takes: 1, ..quiet }, "obstructed by a taken name"),
        (PublishModel { scenario: Scenario::Create, faults: 1, plants: 1, ..quiet }, "a finding, then the operation"),
        (PublishModel { swaps: 2, ..quiet }, "contended"),
        (PublishModel { takes: 1, abandon: true, ..quiet }, "abandoned"),
        (PublishModel { scenario: Scenario::Create, takes: 1, abandon: true, ..quiet }, "abandoned"),
        (PublishModel { scenario: Scenario::SaveOverPending, writes: 1, moves: 1, ..quiet }, "recovers from a fault"),
    ];
    for (model, example) in cases {
        let path = path_to(model, example).into_vec();
        if let Err(divergence) = publish::replay::<H>(model, &path) {
            panic!("{:?}, {example:?}: {divergence:?}\n{}", model.scenario, publish::describe(&path));
        }
    }
}

/// A counterexample from a model with one guard removed does not replay: the engine keeps the guard, so the two agree
/// up to the step where the guard acts and part there, on what the guard protects.
fn the_engine_does_not_follow_a_counterexample_of_a_removed_guard<H: TestHistory>() {
    let cases = [
        (Weakening::NoTargetCheck, Scenario::Update, "settles", EngineStep::WritePending, "step"),
        // A name taken between the exchange and the check: both finish, and only the engine reports the name.
        (Weakening::NoIdentityCheck, Scenario::Update, "settles", EngineStep::WindowCapture, "outcome"),
        (Weakening::PendingAfterAct, Scenario::Create, "settles", EngineStep::Build, "step"),
        (Weakening::NoNamedBuildRule, Scenario::Update, "one role", EngineStep::Cleanup, "retired"),
        (Weakening::NoBuildLog, Scenario::Update, "foreign kept", EngineStep::Cleanup, "retired"),
    ];
    let mut parted_elsewhere = vec![];
    for (weakening, scenario, property, step, field) in cases {
        let model = PublishModel { scenario, weakening, cuts: false, ..FULL };
        let path = path_to(model, property).into_vec();
        let divergence = publish::replay::<H>(model, &path)
            .expect_err(&format!("the engine followed {weakening:?} to break {property:?}"));
        if (divergence.step, divergence.field) != (Some(step), field) {
            parted_elsewhere.push(format!("{weakening:?}: {divergence:?}\n{}", publish::describe(&path)));
        }
    }
    assert!(parted_elsewhere.is_empty(), "{}", parted_elsewhere.join("\n\n"));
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

/// As `path_to`: one thread, so the path is the same on every run.
fn prune_path_to(model: PruneModel, property: &'static str) -> Vec<(prune::State, Option<prune::Action>)> {
    let found = measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).spawn_bfs().join()
    });
    let path = found.discovery(property).unwrap_or_else(|| panic!("{property:?} not reached in {model:?}"));
    path.into_vec()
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

/// The path to each example the replay mode reaches, run again through the engine's stepped prune over the memory
/// backend: the model and the engine agree on the record, the generation's place and files, and the change, wherever
/// they meet. The other examples are out of the replay mode's reach: the memory backend has no swap at a path, mount
/// or granule (the swaps in the gap, swapped before open, other mount, racy), no hook inside the walk's removal (a
/// write in the gap), and kills only between steps, never between a mistaken move and the move back (stranded by a
/// kill; the engine's own test stops it at that hook).
fn the_engine_follows_the_prune_model_on_each_example<H: TestHistory>() {
    use PruneScenario::{Cut, Names, Unreadable, Writes};
    let cases = [
        (Names, "freed"),
        (Names, "moved back"),
        (Names, "stranded reported"),
        (Names, "missing"),
        (Names, "plant saved"),
        (Names, "not empty left"),
        (Names, "unknown identity left"),
        (Writes, "unstable left"),
        (Writes, "changed after capture left"),
        (Writes, "lane capture during walk"),
        (Writes, "captured meanwhile"),
        (Writes, "ignored backed up"),
        (Writes, "carried backed up"),
        (Writes, "cache removed"),
        (Writes, "held kept"),
        (Cut, "resumed after removal began"),
        (Unreadable, "unreadable left"),
    ];
    for (scenario, example) in cases {
        let model = PruneModel { scenario, weakening: PruneWeakening::None, replay: true };
        let path = prune_path_to(model, example);
        if let Err(divergence) = prune::replay::replay::<H>(scenario, &path) {
            panic!("{scenario:?}, {example:?}: {divergence:?}\n{}", prune::replay::describe(&path));
        }
    }
}

/// A counterexample of a removed guard, from the replay mode, does not replay: the engine keeps the guard, so the two
/// agree up to the step where the guard acts and part there, on what the guard protects.
fn the_engine_parts_from_a_prune_counterexample_where_the_guard_acts<H: TestHistory>() {
    use PruneScenario::{Names, Writes};
    let cases = [
        (PruneWeakening::NoCommitCheck, Writes, "no capture undone", PruneStep::Commit, "step"),
        (PruneWeakening::NoReadCheck, Writes, "nothing lost", PruneStep::Commit, "backups"),
        (PruneWeakening::NoCtimeCheck, Writes, "nothing lost", PruneStep::Remove, "step"),
        (PruneWeakening::NoCaptureSet, Names, "nothing lost", PruneStep::Remove, "step"),
        (PruneWeakening::NoMoveCheck, Names, "foreign put back", PruneStep::Move, "step"),
        (PruneWeakening::NoMoveBack, Names, "foreign put back", PruneStep::Move, "foreign"),
        (PruneWeakening::NoHeldCheck, Writes, "nothing lost", PruneStep::Commit, "backups"),
        (PruneWeakening::LaneCaptureIgnoresState, Writes, "no false deletion", PruneStep::Remove, "change"),
    ];
    let mut parted_elsewhere = vec![];
    for (weakening, scenario, property, step, field) in cases {
        let path = prune_path_to(PruneModel { scenario, weakening, replay: true }, property);
        let divergence = prune::replay::replay::<H>(scenario, &path)
            .expect_err(&format!("the engine followed {weakening:?} to break {property:?}"));
        if (divergence.step, divergence.field) != (Some(step), field) {
            parted_elsewhere.push(format!("{weakening:?}: {divergence:?}\n{}", prune::replay::describe(&path)));
        }
    }
    assert!(parted_elsewhere.is_empty(), "{}", parted_elsewhere.join("\n\n"));
}

crate::on_both_histories!(
    the_engine_follows_the_model_on_each_example,
    the_engine_does_not_follow_a_counterexample_of_a_removed_guard,
    the_engine_follows_the_prune_model_on_each_example,
    the_engine_parts_from_a_prune_counterexample_where_the_guard_acts,
);

/// Writes and their hooks, whole, torn or giving up; a create run again; three removals of the journal, its token or
/// its directory; a power cut; two saves that may overlap and a killed save; in every order.
const JOURNAL_LEFT: Left =
    Left { writes: 3, tears: 1, fails: 1, deletions: 3, cuts: 1, kills: 1, saves: 2, creates: 1 };
const JOURNAL: [JournalModel; 2] = [
    JournalModel { mode: JournalMode::NamedBoot, weakening: JournalWeakening::None, left: JOURNAL_LEFT },
    JournalModel { mode: JournalMode::Durable, weakening: JournalWeakening::None, left: JOURNAL_LEFT },
];
/// What the checker must reach, and where the boot is named or not.
const JOURNAL_EXAMPLES: [(&str, &[JournalMode]); 8] = [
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
const JOURNAL_WEAKENINGS: [(JournalWeakening, JournalMode); 15] = [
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
const OWED: &str = "every owed edit stays covered";

fn journal_model(mode: JournalMode) -> JournalModel {
    JOURNAL.into_iter().find(|model| model.mode == mode).expect("a model for each mode")
}

/// The path the checker finds first to `property` in the journal model, on one thread so it is the same every run.
fn journal_path_to(model: JournalModel, property: &'static str) -> Vec<(journal::World, Option<journal::Action>)> {
    let found = measured(&format!("{model:?} until {property:?}"), || {
        let until = HasDiscoveries::AnyOf(BTreeSet::from([property]));
        model.checker().finish_when(until).spawn_bfs().join()
    });
    found.discovery(property).unwrap_or_else(|| panic!("{property:?} not reached in {model:?}")).into_vec()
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

/// Each guard of the file journal is needed: without it an edit whose hook returned is lost to every save.
#[test]
fn each_journal_guard_is_needed() {
    for (weakening, mode) in JOURNAL_WEAKENINGS {
        journal_path_to(JournalModel { weakening, ..journal_model(mode) }, OWED);
    }
}

/// The model's journal reads as the file journal does, and the property holds on what the file journal reads: on each
/// example path, and on no path a weakening breaks the property on, since the file journal keeps every guard.
#[cfg(feature = "test-fault")]
#[test]
fn the_journal_model_reads_as_the_file_journal_does() {
    for (example, modes) in JOURNAL_EXAMPLES {
        for mode in modes {
            let model = journal_model(*mode);
            let path = journal_path_to(model, example);
            journal::replay(&model, &path).unwrap_or_else(|parted| panic!("{example:?} {mode:?}: {parted}\n{path:#?}"));
        }
    }
    for (weakening, mode) in JOURNAL_WEAKENINGS {
        let model = JournalModel { weakening, ..journal_model(mode) };
        let path = journal_path_to(model, OWED);
        assert!(journal::replay(&model, &path).is_err(), "the file journal followed {weakening:?}:\n{path:#?}");
    }
}
