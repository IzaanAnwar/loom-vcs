//! Runs stopped between steps, and other processes acting between them.

use std::time::Duration;

use loom_vcs_core::lanes::backend::CopyBackend;
use loom_vcs_core::lanes::decide::area::{AreaEntry, Logged};
use loom_vcs_core::lanes::decide::{Found, Obstruction};
use loom_vcs_core::lanes::dirty::Dirty;
use loom_vcs_core::lanes::engine::{Op, Saved, Step};
use loom_vcs_core::lanes::ids::{CopyId, GenId};
use loom_vcs_core::lanes::lane::{BackendKind, Binding, LaneState};

use super::fixture::{Store, TestHistory, run_to, text};

const BUDGET: Duration = Duration::from_secs(2);

/// Runs `op` for `steps` steps, then stops it as a kill would. Returns whether it ended first.
fn stop_after<H: TestHistory>(store: &mut Store<H>, copy: CopyId, op: Op, steps: usize) -> bool {
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, op).unwrap();
    (0..steps).any(|_| run.step().unwrap().is_some())
}

fn an_update_stopped_after_any_step_is_finished_by_the_next_one<H: TestHistory>() {
    for steps in 0.. {
        let mut store = Store::<H>::with(&[("a.txt", "1")]);
        let copy = store.create("main");
        store.write(copy, "mine.txt", "edit");
        store.move_change(&[("a.txt", "2")]);
        let ended = stop_after(&mut store, copy, Op::Update, steps);

        let report = store.lanes().update(copy).unwrap();
        assert_eq!(report.obstruction, None, "stopped after {steps} steps");
        assert_eq!(store.lane(copy).pending, None);
        assert_eq!(store.at_name(copy), Found::Prior, "the live generation is at the name");
        assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"), "stopped after {steps} steps");
        assert_eq!(store.read(copy, "mine.txt").as_deref(), Some("edit"));
        assert_eq!(store.change_file("mine.txt").as_deref(), Some("edit"));
        store.assert_no_leak(copy);
        if ended {
            break;
        }
    }
}

fn a_create_or_an_archive_stopped_after_any_step_is_finished_by_the_next_one<H: TestHistory>() {
    for steps in 0.. {
        let mut store = Store::<H>::with(&[("a.txt", "1")]);
        let change = store.change.clone();
        let copy = store.lanes().create("main", &change).map(|(copy, _)| copy).unwrap();
        let ended = stop_after(&mut store, copy, Op::Archive, steps);
        let report = store.lanes().archive(copy).unwrap();
        assert_eq!(report.obstruction, None, "stopped after {steps} steps");
        assert_eq!(store.lane(copy).state, LaneState::Archived, "stopped after {steps} steps");
        assert_eq!(store.read(copy, "a.txt"), None);
        store.assert_no_leak(copy);
        if ended {
            break;
        }
    }
    for steps in 0.. {
        let mut store = Store::<H>::with(&[("a.txt", "1")]);
        let change = store.change.clone();
        let copy = store.lanes().reserve("main", &change).unwrap();
        let ended = stop_after(&mut store, copy, Op::Create, steps);
        let report = store.lanes().start(copy, Op::Create).unwrap().finish().unwrap();
        assert_eq!(report.obstruction, None, "stopped after {steps} steps");
        assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"));
        if ended {
            break;
        }
    }
}

fn the_operation_itself_runs_after_the_publish_it_recovers<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2")]);
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Act);
    drop(run);

    store.move_change(&[("a.txt", "3")]);
    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, None);
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("3"), "the recovered publish, then the update itself");
    store.assert_no_leak(copy);
}

/// An update killed after its act, then the same late write lands in the generation it retired and through the name.
/// The archive that recovers the update carries the write and chains an update that finds nothing new to publish;
/// the archive itself still runs after that.
fn the_operation_runs_after_a_recovered_publish_whose_chained_update_finds_nothing_new<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    run_to(&mut store.lanes().start(copy, Op::Update).unwrap(), Step::Check);
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();
    store.write(copy, "late.txt", "late");

    let report = store.lanes().archive(copy).unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
    assert_eq!(store.lane(copy).state, LaneState::Archived, "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
    store.assert_no_leak(copy);
}

fn a_name_taken_before_the_update_is_never_moved_and_stops_the_copy<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    store.move_change(&[("a.txt", "2")]);

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName));
    assert_eq!(store.at_name(copy), Found::Foreign);
}

fn a_name_taken_during_the_publish_is_swapped_back_and_the_built_generation_retires<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Act);
    outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    let report = run.finish().unwrap();

    assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName));
    assert!(!report.published);
    assert_eq!(store.at_name(copy), Found::Foreign, "the foreign entry is back at the name");
    assert_eq!(store.lane(copy).pending, None);
    store.assert_no_leak(copy);
}

/// A create whose name another process takes just before its rename: the build retires, and the copy stays reserved.
fn create_with_its_name_taken<H: TestHistory>(store: &mut Store<H>) -> CopyId {
    let change = store.change.clone();
    let copy = store.lanes().reserve("main", &change).unwrap();
    let place = store.lane(copy).place;
    let outside = store.outside.clone();
    let report = {
        let mut lanes = store.lanes();
        let mut run = lanes.start(copy, Op::Create).unwrap();
        run_to(&mut run, Step::Act);
        outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
        run.finish().unwrap()
    };
    assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName), "{report:?}");
    assert_eq!(store.retired(copy).len(), 1, "the build retires");
    assert_eq!(store.lane(copy).state, LaneState::Reserved);
    copy
}

/// An update killed after its exchange, whose replaced generation another process then removes from the slot: no
/// operation records the publish without the generation it retires, and a person's abandon keeps the published
/// generation live.
fn a_prior_generation_removed_after_the_exchange_stops_the_copy_until_a_person_abandons<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    run_to(&mut store.lanes().start(copy, Op::Update).unwrap(), Step::Check);
    let next = store.lane(copy).pending.unwrap().next.unwrap();
    assert!(store.outside.move_away(&place, &old).unwrap());

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::PriorMissing), "{report:?}");
    assert!(store.lane(copy).pending.is_some(), "nothing is recorded");

    store.lanes().abandon(copy).unwrap();
    let lane = store.lane(copy);
    assert_eq!((lane.state, lane.live.map(|g| g.id), lane.pending), (LaneState::Active, Some(next.id), None));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    assert_eq!(store.lanes().update(copy).unwrap().obstruction, None);
}

/// A name taken during a create's rename: the build retires, and the copy reports the name. Each retry while the name
/// stays taken looks at the name before it builds, so it builds nothing.
fn a_create_retried_while_its_name_is_taken_builds_nothing<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = create_with_its_name_taken(&mut store);
    let place = store.lane(copy).place;
    let built = store.outside.area_view(&place).unwrap().built.len();

    for _ in 0..2 {
        let report = store.lanes().start(copy, Op::Create).unwrap().finish().unwrap();
        assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName), "{report:?}");
    }
    assert_eq!(store.outside.area_view(&place).unwrap().built.len(), built, "no retry built a generation");
    assert_eq!(store.read(copy, "theirs.txt").as_deref(), Some("theirs"));
}

/// An archive closes a copy whose create never published: the build stays retired in its slot for a prune, the entry
/// at the name is left where it is, and the name is free for another copy.
fn a_copy_whose_create_never_published_is_archived_and_its_name_freed<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = create_with_its_name_taken(&mut store);

    let report = store.lanes().archive(copy).unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
    let lane = store.lane(copy);
    assert_eq!((lane.state, lane.pending, lane.live), (LaneState::Archived, None, None));
    assert_eq!(store.retired(copy).len(), 1, "the build stays retired, for a prune");
    assert_eq!(store.read(copy, "theirs.txt").as_deref(), Some("theirs"), "the entry at the name is left");
    store.assert_no_leak(copy);
    let change = store.change.clone();
    assert_ne!(store.lanes().reserve("main", &change).unwrap(), copy, "the name is free for another copy");
}

/// Another process exchanges the name and the build's slot back after each act of an update. Loom acts again once;
/// when that act is undone too, it stops and leaves the publish pending, and the next update, with nobody in the way,
/// recovers it and publishes.
fn a_publish_another_process_keeps_undoing_is_left_pending_after_one_more_act<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);
    // Numbers are given in order, so the build takes the one after the live generation's.
    let slot = GenId(store.lane(copy).live.unwrap().id.0 + 1);

    let outside = store.outside.clone();
    let report = {
        let mut lanes = store.lanes();
        let mut run = lanes.start(copy, Op::Update).unwrap();
        run_to(&mut run, Step::Check);
        outside.exchange(&place, slot).unwrap();
        assert!(run.step().unwrap().is_none());
        assert_eq!(run.at(), Step::Act, "the act is done again once");
        assert!(run.step().unwrap().is_none());
        outside.exchange(&place, slot).unwrap();
        run.finish().unwrap()
    };
    assert_eq!(report.obstruction, Some(Obstruction::Contended), "{report:?}");
    assert!(store.lane(copy).pending.is_some(), "left pending for the next operation");

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
    assert_eq!(store.lane(copy).pending, None);
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    store.assert_no_leak(copy);
}

fn entries_planted_in_the_area_are_kept_backed_up_and_never_reused_as_a_slot<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Build);
    for n in 1..=4 {
        outside.plant_slot(&place, GenId(n), &[("held.txt", b"a process's file")]).unwrap();
    }
    let report = run.finish().unwrap();
    assert!(report.published, "{report:?}");
    assert!(store.lane(copy).live.unwrap().id > GenId(4), "the build skipped every occupied slot");

    let report = store.lanes().update(copy).unwrap();
    assert!(report.found.len() >= 3, "planted entries are reported: {report:?}");
    let trees = store.history.trees();
    let backups = store.history.backups();
    let held = backups.iter().filter_map(|tree| trees.file(tree, "held.txt").unwrap().map(|f| text(f.bytes)));
    assert_eq!(held.count(), report.found.len(), "each planted entry is backed up");
}

/// A create killed after its rename, with an entry another process then planted in the slot the rename left. Returns
/// the copy, its area and that slot.
fn create_killed_after_its_rename_then_slot_planted<H: TestHistory>() -> (Store<H>, CopyId, Binding, GenId) {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let change = store.change.clone();
    let copy = store.lanes().reserve("main", &change).unwrap();
    let place = store.lane(copy).place;
    run_to(&mut store.lanes().start(copy, Op::Create).unwrap(), Step::Check);
    let slot = store.lane(copy).pending.expect("killed after the act").slot;
    store.outside.plant_slot(&place, slot, &[("theirs.txt", b"theirs")]).unwrap();
    (store, copy, place, slot)
}

/// A create killed after its rename, then another process plants an entry in the slot the rename left. Finishing the
/// create finds the plant, which is a finding and not a stop: the update that recovers the create publishes in the
/// same call, and the entry stays in its slot.
fn an_update_after_a_create_that_met_a_planted_slot_publishes_in_one_call<H: TestHistory>() {
    let (mut store, copy, place, slot) = create_killed_after_its_rename_then_slot_planted::<H>();
    store.move_change(&[("a.txt", "2")]);
    let report = store.lanes().update(copy).unwrap();
    assert_eq!((report.recovered, report.obstruction), (Some(Obstruction::ForeignInSlot), None), "{report:?}");
    assert!(report.published, "{report:?}");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    let theirs = store.outside.area_view(&place).unwrap().slots[&slot].clone();
    assert_eq!(store.read_generation(&theirs, "theirs.txt").as_deref(), Some("theirs"), "kept in its slot");
    store.assert_no_leak(copy);
}

/// The same plant met by an archive: the archive recovers the create, reports the plant as a finding, and archives
/// the copy in the same call.
fn an_archive_after_a_create_that_met_a_planted_slot_archives_in_one_call<H: TestHistory>() {
    let (mut store, copy, place, slot) = create_killed_after_its_rename_then_slot_planted::<H>();
    let report = store.lanes().archive(copy).unwrap();
    assert_eq!((report.recovered, report.obstruction), (Some(Obstruction::ForeignInSlot), None), "{report:?}");
    assert_eq!(store.lane(copy).state, LaneState::Archived);
    let theirs = store.outside.area_view(&place).unwrap().slots[&slot].clone();
    assert_eq!(store.read_generation(&theirs, "theirs.txt").as_deref(), Some("theirs"), "kept in its slot");
    store.assert_no_leak(copy);
}

/// The same plant met by a save: the save only records the create, and defers with the plant as its finding, since
/// once recorded the publish is no longer pending and no later operation reports it. The next save saves.
fn a_save_after_a_create_that_met_a_planted_slot_defers_with_the_plant_as_its_finding<H: TestHistory>() {
    let (mut store, copy, _, _) = create_killed_after_its_rename_then_slot_planted::<H>();
    store.write(copy, "a.txt", "2");
    let saved = store.lanes().save(copy, &Dirty::Unknown, BUDGET).unwrap();
    assert!(
        matches!(&saved, Saved::Deferred { recovered: Some(Obstruction::ForeignInSlot), .. }),
        "the plant is reported: {saved:?}"
    );
    assert_eq!(store.lane(copy).pending, None, "recorded");

    let saved = store.lanes().save(copy, &Dirty::nothing(), BUDGET).unwrap();
    assert!(matches!(&saved, Saved::Done(report) if report.in_history && report.recovered.is_none()), "{saved:?}");
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
}

/// A backup stands for an entry's bytes: an entry that cannot be read is an error, never an empty backup. Only one gone
/// since it was listed backs up empty.
fn an_entry_that_cannot_be_read_is_an_error_and_never_an_empty_backup<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let malformed = Binding { backend: BackendKind::Directory, version: 1, bytes: Box::new([1]) };
    assert!(store.backend.capture_entry(store.history.trees_mut(), &malformed).is_err());

    let mut gone = store.lane(copy).place;
    gone.bytes = u64::MAX.to_be_bytes().into();
    let empty = store.history.trees_mut().empty_tree().unwrap();
    assert_eq!(store.backend.capture_entry(store.history.trees_mut(), &gone).unwrap(), empty);
}

/// Another process takes the fresh slot an archive recorded, before the archive's rename: the copy stays at its
/// name, and the entry is kept, backed up once and reported by every run until a person clears the slot.
fn an_entry_planted_in_the_slot_an_archive_names_is_kept_backed_up_and_reported<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;

    run_to(&mut store.lanes().start(copy, Op::Archive).unwrap(), Step::Act);
    let slot = store.lane(copy).pending.unwrap().slot;
    store.outside.plant_slot(&place, slot, &[("held.txt", b"a process's file")]).unwrap();
    let first = store.lanes().archive(copy).unwrap();

    let second = store.lanes().archive(copy).unwrap();
    for report in [&first, &second] {
        assert_eq!(report.obstruction, Some(Obstruction::ForeignInSlot), "{report:?}");
        assert_eq!(report.found.len(), 1, "reported by every run while the archive names its slot: {report:?}");
    }
    let trees = store.history.trees();
    let held = store.history.backups().iter().filter(|t| trees.file(t, "held.txt").unwrap().is_some()).count();
    assert_eq!(held, 1, "and backed up once");
    let backup = first.found[0].backup.as_ref().expect("the first sighting names its backup");
    assert_eq!(trees.file(backup, "held.txt").unwrap().map(|f| text(f.bytes)).as_deref(), Some("a process's file"));
    assert_eq!(second.found[0].backup, None, "a later sighting makes none");
    assert_eq!(first.found[0].at, AreaEntry::Slot { generation: slot, logged: Logged::No });
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"), "the copy is still at its name");
}

/// An update leaves the replaced generation in the slot of the one now at the name, so an archive that moved the copy
/// into its own generation's slot would meet it. Each archive takes a number never used before.
fn an_archive_after_an_update_moves_the_copy_into_a_fresh_slot<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let live = store.lane(copy).live.unwrap();
    let replaced = store.retired(copy).remove(0);
    assert_eq!(replaced.slot, live.id, "the replaced generation sits in the slot the live one was built in");

    let report = store.lanes().archive(copy).unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
    assert_eq!(store.lane(copy).state, LaneState::Archived);
    let retired = store.retired(copy);
    let archived = retired.iter().find(|r| r.generation.id == live.id).expect("the archived generation retired");
    assert!(archived.slot > live.id, "a fresh slot: {}", archived.slot);
    store.assert_no_leak(copy);
}

/// Kills an update or a create just before its act, then replaces the build in its slot with an entry of another
/// process's. The next run finds the build in neither place: it drops the publish and builds again in a fresh slot.
fn a_build_replaced_in_its_slot_before_the_act_is_dropped_and_built_again<H: TestHistory>() {
    for op in [Op::Update, Op::Create] {
        let mut store = Store::<H>::with(&[("a.txt", "1")]);
        let change = store.change.clone();
        let copy = match op {
            Op::Create => store.lanes().reserve("main", &change).unwrap(),
            _ => store.create("main"),
        };
        store.move_change(&[("a.txt", "2")]);
        let place = store.lane(copy).place;
        {
            let mut lanes = store.lanes();
            let mut killed = lanes.start(copy, op).unwrap();
            run_to(&mut killed, Step::Act);
        }
        let slot = store.lane(copy).pending.expect("killed before the act").slot;
        store.outside.replace_slot(&place, slot, &[("theirs.txt", b"theirs")]).unwrap();

        let report = store.lanes().start(copy, op).unwrap().finish().unwrap();
        assert_eq!(report.obstruction, None, "{op:?}: {report:?}");
        assert!(report.published, "{op:?}: {report:?}");
        assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"), "{op:?}");
        let [theirs] = &report.found[..] else { panic!("{op:?}: the entry in the slot is reported: {report:?}") };
        assert_eq!(theirs.at, AreaEntry::Slot { generation: slot, logged: Logged::OtherIdentity });
        assert_eq!(store.read_generation(&theirs.binding, "theirs.txt").as_deref(), Some("theirs"), "kept");
        assert_ne!(store.lane(copy).live.unwrap().id, slot, "built in a fresh slot");
        store.assert_no_leak(copy);
    }
}

/// A create killed before its act, whose build then left its slot, as an area on a volume a reboot clears loses it:
/// nothing of loom's is at either place, so the next run drops the publish and builds again in a fresh slot.
fn a_create_whose_build_vanished_before_the_act_builds_again<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let change = store.change.clone();
    let copy = store.lanes().reserve("main", &change).unwrap();
    let place = store.lane(copy).place;
    run_to(&mut store.lanes().start(copy, Op::Create).unwrap(), Step::Act);
    let pending = store.lane(copy).pending.expect("killed before the act");
    let build = pending.next.expect("a create names its build");
    assert!(store.outside.move_away(&place, &build.binding).unwrap());

    let report = store.lanes().start(copy, Op::Create).unwrap().finish().unwrap();
    assert_eq!(report.obstruction, None, "{report:?}");
    assert!(report.published, "{report:?}");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"));
    assert_ne!(store.lane(copy).live.unwrap().id, pending.slot, "built again in a fresh slot");
    store.assert_no_leak(copy);
}

/// The gap between loom's last check of the slot and its exchange: an entry put in the build's slot there is carried
/// to the name. Loom cannot tell that from a name taken after the exchange, so it reports the entry at the name and
/// moves nothing more; the build stays the live generation, wherever the other process put it.
fn a_build_replaced_between_its_check_and_the_exchange_is_reported_at_the_name<H: TestHistory>() {
    let mut store = Store::<H>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.move_change(&[("a.txt", "2")]);
    // Numbers are given in order, so the build takes the one after the live generation's.
    let slot = GenId(store.lane(copy).live.unwrap().id.0 + 1);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Act);
    outside.replace_slot(&place, slot, &[("theirs.txt", b"theirs")]).unwrap();
    let report = run.finish().unwrap();

    assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName), "{report:?}");
    assert_eq!(store.at_name(copy), Found::Foreign);
    let lane = store.lane(copy);
    assert_eq!((lane.pending, lane.live.map(|live| live.id)), (None, Some(slot)));
    assert_eq!(store.read(copy, "theirs.txt").as_deref(), Some("theirs"), "nothing removed");
}

crate::on_both_histories!(
    an_update_stopped_after_any_step_is_finished_by_the_next_one,
    a_create_or_an_archive_stopped_after_any_step_is_finished_by_the_next_one,
    the_operation_itself_runs_after_the_publish_it_recovers,
    a_name_taken_before_the_update_is_never_moved_and_stops_the_copy,
    a_name_taken_during_the_publish_is_swapped_back_and_the_built_generation_retires,
    entries_planted_in_the_area_are_kept_backed_up_and_never_reused_as_a_slot,
    an_entry_planted_in_the_slot_an_archive_names_is_kept_backed_up_and_reported,
    an_archive_after_an_update_moves_the_copy_into_a_fresh_slot,
    a_build_replaced_in_its_slot_before_the_act_is_dropped_and_built_again,
    a_build_replaced_between_its_check_and_the_exchange_is_reported_at_the_name,
);

crate::on_memory_history!(
    the_operation_runs_after_a_recovered_publish_whose_chained_update_finds_nothing_new,
    a_prior_generation_removed_after_the_exchange_stops_the_copy_until_a_person_abandons,
    a_create_retried_while_its_name_is_taken_builds_nothing,
    a_copy_whose_create_never_published_is_archived_and_its_name_freed,
    a_publish_another_process_keeps_undoing_is_left_pending_after_one_more_act,
    an_update_after_a_create_that_met_a_planted_slot_publishes_in_one_call,
    an_archive_after_a_create_that_met_a_planted_slot_archives_in_one_call,
    a_save_after_a_create_that_met_a_planted_slot_defers_with_the_plant_as_its_finding,
    an_entry_that_cannot_be_read_is_an_error_and_never_an_empty_backup,
    a_create_whose_build_vanished_before_the_act_builds_again,
);
