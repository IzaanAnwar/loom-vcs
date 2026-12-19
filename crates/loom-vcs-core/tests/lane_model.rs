//! The model checker's proof of the lane protocol. Each model explores every interleaving of the protocol's steps with
//! kills, power cuts and the outside world. The full protocol must hold every property; each weakened protocol, with
//! one guard removed, must break one, which shows the guard is needed.

#[path = "lanes_engine/fixture.rs"]
#[allow(dead_code)]
mod fixture;
#[path = "lane_model/ns.rs"]
mod ns;
#[path = "lane_model/progress.rs"]
mod progress;
#[path = "lane_model/prune/mod.rs"]
mod prune;
#[path = "lane_model/publish/mod.rs"]
mod publish;

use stateright::{Checker, Expectation, Model as _};

use self::progress::ProgressModel;
use self::prune::{PruneModel, Scenario as PruneScenario, Weakening as PruneWeakening};
use self::publish::{PublishModel, Scenario, Weakening};

const SCENARIOS: [Scenario; 3] = [Scenario::Create, Scenario::Update, Scenario::Archive];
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
    cuts: true,
};

fn publish(scenario: Scenario, weakening: Weakening) -> impl Checker<PublishModel> {
    check(PublishModel { scenario, weakening, ..FULL })
}

fn check(model: PublishModel) -> impl Checker<PublishModel> {
    model.checker().threads(2).spawn_bfs().join()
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
        cuts: true,
    };
    let cases = [
        (PublishModel { moves: 3, faults: 1, ..quiet }, "three rebuilds"),
        (PublishModel { plants: 3, ..quiet }, "three collisions"),
        (PublishModel { scenario: Scenario::Create, plants: 3, ..quiet }, "three collisions"),
        (PublishModel { writes: 2, moves: 1, faults: 1, ..quiet }, "a write in both windows"),
        (PublishModel { replaces: 1, writes: 1, faults: 1, ..quiet }, "a build replaced before the act"),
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
    ];
    for (weakening, scenario, property) in cases {
        let checker = publish(scenario, weakening);
        assert!(checker.discovery(property).is_some(), "{weakening:?} in {scenario:?} kept {property:?}");
    }
}

/// The path to each example, from models whose faults are kills only, run again through the engine: the model and
/// the engine agree on the lane record and the area after every step.
#[test]
fn the_engine_follows_the_model_on_each_example() {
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
    ];
    for (model, example) in cases {
        let path = check(model).discovery(example).unwrap_or_else(|| panic!("{example:?} not reached in {model:?}"));
        publish::replay(model.scenario, path.into_vec());
    }
}

/// A counterexample from a model with one guard removed does not replay: the engine keeps the guard, so the two part
/// where the guard acts.
#[test]
fn the_engine_does_not_follow_a_counterexample_of_a_removed_guard() {
    let cases = [
        (Weakening::NoTargetCheck, Scenario::Update, "settles"),
        (Weakening::NoIdentityCheck, Scenario::Update, "settles"),
        (Weakening::PendingAfterAct, Scenario::Create, "settles"),
        (Weakening::NoNamedBuildRule, Scenario::Update, "one role"),
        (Weakening::NoBuildLog, Scenario::Update, "foreign kept"),
    ];
    for (weakening, scenario, property) in cases {
        let model = PublishModel { scenario, weakening, cuts: false, ..FULL };
        let path = check(model).discovery(property).unwrap_or_else(|| panic!("{weakening:?} kept {property:?}"));
        let replayed = std::panic::catch_unwind(|| publish::replay(scenario, path.into_vec()));
        assert!(replayed.is_err(), "the engine followed {weakening:?} to break {property:?}");
    }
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
    PruneModel { scenario, weakening }.checker().threads(2).spawn_bfs().join()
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
        (PruneWeakening::NoMoveFence, Names, "record outlives generation"),
        (PruneWeakening::NoRootFence, Names, "record outlives generation"),
        (PruneWeakening::WholeAfterRemovalBegan, Writes, "no false deletion"),
        (PruneWeakening::LaneCaptureIgnoresState, Writes, "no false deletion"),
        (PruneWeakening::NoLaneSaveCheck, Writes, "no false deletion"),
    ];
    for (weakening, scenario, property) in cases {
        let checker = prune(scenario, weakening);
        assert!(checker.discovery(property).is_some(), "{weakening:?} in {scenario:?} kept {property:?}");
    }
}
