//! The lane engine over the memory history and each backend: what a person and a writer in the copy see through
//! create, update and archive, interrupted runs, foreign entries, prunes, and a store at scale. A test that is generic
//! over the disk runs on the memory backend and on real directories; one that needs a step-by-step hook into the
//! backend runs on the memory backend only.

/// Runs each named test, generic over the disk, once on the memory backend and once on real directories.
macro_rules! on_both_backends {
    ($($test:ident),+ $(,)?) => {
        mod memory {
            $(#[test]
            fn $test() {
                super::$test::<loom_vcs_core::lanes::memory::Outside>()
            })+
        }
        #[cfg(unix)]
        mod directory {
            $(#[test]
            fn $test() {
                super::$test::<crate::on_disk::Directory>()
            })+
        }
    };
}

#[path = "lanes_engine/abandon.rs"]
mod abandon;
#[path = "lanes_engine/captures.rs"]
mod captures;
#[path = "lanes_engine/contention.rs"]
mod contention;
#[path = "lanes_engine/disk.rs"]
mod disk;
#[path = "lanes_engine/fixture.rs"]
mod fixture;
#[cfg(unix)]
#[path = "lanes_engine/directory.rs"]
mod on_disk;
#[path = "lanes_engine/prune.rs"]
mod prune;
#[path = "lanes_engine/recovery.rs"]
mod recovery;
#[path = "lanes_engine/scale.rs"]
mod scale;

use loom_vcs_core::Error;
use loom_vcs_core::lanes::backend::HeldBy;
use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::engine::{Behind, Chain, Op, Step, Why};
use loom_vcs_core::lanes::history::{ChangeTree, History};
use loom_vcs_core::lanes::lane::LaneState;

use self::disk::Disk;
use self::fixture::{Store, run_to, text};

fn a_new_copy_shows_its_change_and_an_update_publishes_where_the_change_moved<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("1"));

    store.move_change(&[("a.txt", "2")]);
    let report = store.lanes().update(copy).unwrap();
    assert!(report.published && report.obstruction.is_none(), "{report:?}");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    assert_eq!(store.retired(copy).len(), 1, "the replaced generation retires");
    store.assert_no_leak(copy);
}

fn edits_in_the_copy_reach_the_change_before_the_copy_moves_on<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.write(copy, "b.txt", "mine");
    store.move_change(&[("a.txt", "2")]);

    store.lanes().update(copy).unwrap();
    assert_eq!(store.change_file("b.txt").as_deref(), Some("mine"));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    assert_eq!(store.read(copy, "b.txt").as_deref(), Some("mine"));
}

fn a_write_right_after_an_update_reaches_the_change<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1111")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2222")]);
    store.lanes().update(copy).unwrap();
    store.write(copy, "a.txt", "3333");

    store.lanes().update(copy).unwrap();
    assert_eq!(store.change_file("a.txt").as_deref(), Some("3333"), "the same size, written just after the exchange");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("3333"));
}

fn an_update_with_nothing_new_publishes_nothing<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let live = store.lane(copy).live;

    let report = store.lanes().update(copy).unwrap();
    assert!(!report.published, "{report:?}");
    assert_eq!(store.lane(copy).live, live);
}

fn untracked_and_ignored_files_move_to_the_new_generation<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    store.ignore("target/");
    let copy = store.create("main");
    store.write(copy, "target/out", "built");
    store.move_change(&[("a.txt", "2")]);

    store.lanes().update(copy).unwrap();
    assert_eq!(store.read(copy, "target/out").as_deref(), Some("built"));
    assert_eq!(store.change_file("target/out"), None, "ignored files never enter the change");
}

fn a_write_through_the_old_generation_during_the_publish_is_carried_and_published<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::WindowCapture);
    outside.write(&old, "late.txt", Some(b"written while the copy moved")).unwrap();
    let report = run.finish().unwrap();

    assert_eq!((report.chain, report.behind.clone()), (Chain::Published, Some(Behind::Current)), "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("written while the copy moved"));
    assert_eq!(store.read(copy, "late.txt").as_deref(), Some("written while the copy moved"));
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
}

/// Late writes land again during the update that publishes the first ones: one chain per operation, so the second
/// batch is in the change and the report says the copy is behind it.
fn late_writes_during_the_chained_update_are_carried_and_reported_as_behind<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let first = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    outside.hold(&first, HeldBy::CurrentDirectory).unwrap();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::WindowCapture);
    outside.write(&first, "late.txt", Some(b"one")).unwrap();
    run.step().unwrap();
    run_to(&mut run, Step::WindowCapture);
    outside.write(&first, "later.txt", Some(b"two")).unwrap();
    let report = run.finish().unwrap();

    assert_eq!(report.chain, Chain::LimitReached, "{report:?}");
    assert!(matches!(report.behind, Some(Behind::Behind { .. })), "{report:?}");
    assert_eq!(store.change_file("later.txt").as_deref(), Some("two"), "carried into the change");
    assert_eq!(store.read(copy, "later.txt"), None, "not published yet");
    assert_eq!(store.lanes().update(copy).unwrap().behind, Some(Behind::Current));
    assert_eq!(store.read(copy, "later.txt").as_deref(), Some("two"));
}

/// The update that would publish late writes stops: the report says so, and the writes are in the change.
fn a_chained_update_that_stops_is_reported<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    let first = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::WindowCapture);
    outside.write(&first, "late.txt", Some(b"late")).unwrap();
    run.step().unwrap();
    outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    let report = run.finish().unwrap();

    assert_eq!(report.chain, Chain::Stopped(Obstruction::ForeignAtName), "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
}

/// A stopped copy says where it stands: an update helps when the change moved, and none helps when it is gone.
fn a_stopped_copy_reports_how_far_behind_its_change_it_is<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    store.outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();
    store.move_change(&[("a.txt", "2")]);
    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ForeignAtName));
    assert!(matches!(report.behind, Some(Behind::Behind { .. })), "{report:?}");

    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Gone);
    store.write(copy, "mine.txt", "edit");
    let report = store.lanes().update(copy).unwrap();
    assert_eq!((report.obstruction, report.behind.clone()), (Some(Obstruction::ChangeGone), Some(Behind::ChangeGone)));
    let [backup] = &report.backups[..] else { panic!("the copy's edit is backed up: {report:?}") };
    assert_eq!(backup.why, Why::ChangeGone);
    assert_eq!(
        store.history.trees().file(&backup.tree, "mine.txt").unwrap().map(|f| text(f.bytes)).as_deref(),
        Some("edit")
    );
    assert_eq!(store.lanes().archive(copy).unwrap().behind, None, "an archived copy stands nowhere");
}

fn archiving_frees_the_name_for_a_new_copy_and_names_are_unique_by_their_folded_form<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("Main");
    let change = store.change.clone();
    let taken = store.lanes().create("MAIN", &change).unwrap_err();
    assert!(matches!(taken, Error::Refused(_)), "{taken:?}");

    store.write(copy, "notes.txt", "kept");
    store.lanes().archive(copy).unwrap();
    assert_eq!(store.lane(copy).state, LaneState::Archived);
    assert_eq!(store.read(copy, "a.txt"), None, "the copy left its name");
    assert_eq!(store.change_file("notes.txt").as_deref(), Some("kept"), "an archive carries the copy's edits");

    let again = store.create("main");
    assert_ne!(again, copy);
    assert_eq!(store.read(again, "notes.txt").as_deref(), Some("kept"));
}

fn a_divergent_change_stops_the_copy_and_its_edits_are_kept_whole<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.write(copy, "mine.txt", "edit");
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Divergent);

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ChangeDivergent));
    assert_eq!(store.read(copy, "mine.txt").as_deref(), Some("edit"), "the copy is left as it is");
    let trees = store.history.trees();
    let kept = store.history.backups().iter().any(|t| trees.file(t, "mine.txt").unwrap().is_some());
    assert!(kept, "no commit could take the edits, so a backup holds them");
}

fn a_copy_whose_change_was_abandoned_can_still_be_archived<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let change = store.change.clone();
    store.history.set_change(&change, ChangeTree::Gone);

    let report = store.lanes().update(copy).unwrap();
    assert_eq!(report.obstruction, Some(Obstruction::ChangeGone));
    let report = store.lanes().archive(copy).unwrap();
    assert_eq!(report.obstruction, None);
    assert_eq!(store.lane(copy).state, LaneState::Archived);
}

fn a_save_takes_the_publisher_lock_after_three_lost_compares_so_busy_writers_cannot_starve_it<D: Disk>() {
    for (others, longest) in [(2, 2), (50, 3)] {
        let mut store = Store::<D>::with(&[("a.txt", "1")]);
        let copy = store.create("main");
        store.move_change(&[("a.txt", "2")]);
        store.history.interfere(others);
        let report = store.lanes().update(copy).unwrap();
        assert!(report.published, "{others} other writers: {report:?}");
        assert_eq!(store.history.longest_losing(), longest, "{others} other writers");
        assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    }
}

/// On a volume that refuses to clone, an update carries each ignored file down the ladder to a copy, whole and with its
/// time, so a tool sees the file it made.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn a_volume_that_refuses_to_clone_carries_every_file_whole_by_copying() {
    use loom_vcs_core::wc::clone::{file_ladder, refusing};
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    store.ignore("target/");
    let copy = store.create("main");
    let big = "x".repeat(300_000);
    store.write(copy, "target/big", &big);
    store.write(copy, "target/out", "built");
    store.move_change(&[("a.txt", "2")]);
    let at_name = loom_vcs_core::wc::disk::DiskBackend::path_of(&store.lane(copy).place).unwrap();
    let modified = || std::fs::metadata(at_name.join("target/big")).unwrap().modified().unwrap();
    let written = modified();

    let clone_rungs = &file_ladder()[..file_ladder().len() - 1];
    let report = refusing(clone_rungs, || store.lanes().update(copy).unwrap());
    assert!(report.published, "{report:?}");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("2"));
    assert_eq!(store.read(copy, "target/big").as_deref(), Some(big.as_str()));
    assert_eq!(store.read(copy, "target/out").as_deref(), Some("built"));
    assert_eq!(modified(), written, "a tool sees the file it made");
}

/// A full walk opens only the files whose stat moved since the last read, and the first save after a build reads only
/// what was written since: the build recorded what it wrote.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn a_full_walk_reads_only_what_changed_since_the_last_read() {
    let mut store = Store::<on_disk::Directory>::with(&twenty_files());
    let copy = store.create("main");
    assert_eq!(saved_reads(&mut store, copy), 0, "the build's record vouches for every file it wrote");

    store.write(copy, "f03.txt", "diff");
    store.write(copy, "new.txt", "mine");
    assert_eq!(saved_reads(&mut store, copy), 2, "only the changed file and the new one are read");
    assert_eq!(store.change_file("f03.txt").as_deref(), Some("diff"));
    assert_eq!(store.change_file("new.txt").as_deref(), Some("mine"));
    assert_eq!(saved_reads(&mut store, copy), 0);

    store.edit_change("f05.txt", "next");
    let report = store.lanes().update(copy).unwrap();
    assert!(report.published, "{report:?}");
    assert_eq!(saved_reads(&mut store, copy), 0, "the build recorded every file it wrote");
}

/// A file stamped in the same tick as a record is read again at every save until the volume's clock moves past it,
/// since a later write in that tick could leave its stat as it was; a record from before the clock went back is not
/// trusted.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn a_file_stamped_in_its_records_tick_is_read_until_the_clock_moves_past_it() {
    use std::os::unix::fs::MetadataExt as _;
    use std::sync::{Arc, Mutex};

    use loom_vcs_core::wc::disk::{DiskBackend, Time};
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "same")]);
    let clock = Arc::new(Mutex::new(Time::default()));
    let stamps = clock.clone();
    store.backend.settings_mut().stamp = Arc::new(move |_| Ok(*stamps.lock().unwrap()));
    let copy = store.create("main");
    store.write(copy, "a.txt", "diff");
    let at_name = DiskBackend::path_of(&store.lane(copy).place).unwrap();
    let file = std::fs::metadata(at_name.join("a.txt")).unwrap();
    let written =
        Time { sec: file.mtime(), nsec: file.mtime_nsec() }.max(Time { sec: file.ctime(), nsec: file.ctime_nsec() });
    *clock.lock().unwrap() = written;

    assert_eq!(saved_reads(&mut store, copy), 1, "its stat moved");
    assert_eq!(saved_reads(&mut store, copy), 1, "stamped in the record's own tick");
    *clock.lock().unwrap() = Time { nsec: written.nsec + 1, ..written };
    assert_eq!(saved_reads(&mut store, copy), 1, "the last record was still in its tick");
    assert_eq!(saved_reads(&mut store, copy), 0, "the clock moved past it");
    *clock.lock().unwrap() = Time { sec: written.sec - 1, ..written };
    assert_eq!(saved_reads(&mut store, copy), 1, "the clock went back past the record");
    assert_eq!(store.change_file("a.txt").as_deref(), Some("diff"));
}

/// A write through a shared mapping moves no stamp the record compares, on APFS until the mapping goes, so a save reads
/// every file a process maps writable, whatever its record says.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn a_write_through_a_live_mapping_reaches_the_change_while_the_record_holds() {
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "aaaa"), ("b.txt", "bbbb")]);
    let copy = store.create("main");
    assert_eq!(saved_reads(&mut store, copy), 0, "the record holds");
    let at_name = loom_vcs_core::wc::disk::DiskBackend::path_of(&store.lane(copy).place).unwrap();
    let _writer = on_disk::Holder::start("write", &at_name.join("a.txt"), &["mmmm"]);

    // Linux moves the stamps at the first write to a clean page, so the save reads the file before the look names it,
    // and again once it does: a later write to the dirty page would move nothing.
    let reads = if cfg!(target_os = "linux") { 2 } else { 1 };
    assert_eq!(saved_reads(&mut store, copy), reads, "only the mapped file is read");
    assert_eq!(store.change_file("a.txt").as_deref(), Some("mmmm"));
}

/// The look at the processes ends before an update lists its retired generations, so one only that look sees held is
/// read in the same save, and what the holder wrote is carried and published by that update.
#[cfg(unix)]
#[test]
fn a_generation_the_update_s_look_sees_held_is_read_before_the_update_ends() {
    use loom_vcs_core::lanes::backend::CopyBackend as _;
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    for text in ["2", "3"] {
        store.move_change(&[("a.txt", text)]);
        store.lanes().update(copy).unwrap();
    }
    let place = store.lane(copy).place;
    store.backend.look(&place).unwrap();
    store.backend.looked(&place).unwrap();
    assert_eq!(store.backend.written(&place).unwrap(), vec![], "no process holds it, and it was read since");

    store.outside.hold(&old, HeldBy::CurrentDirectory).unwrap();
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();
    store.move_change(&[("a.txt", "4")]);
    let report = store.lanes().update(copy).unwrap();
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"), "{report:?}");
    assert_eq!(store.read(copy, "late.txt").as_deref(), Some("late"), "published");
    assert_eq!(store.read(copy, "a.txt").as_deref(), Some("4"));
}

/// A write through a shared mapping of the live generation may move no stamp (on APFS none until the mapping goes), and
/// the look that names the file ends after the save: the build writes the file from the target instead of keeping its
/// clone, and the capture of the generation the exchange retires reads it, wherever that generation now is.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn a_write_through_a_mapping_during_an_update_is_left_out_of_the_build_and_carried_after_the_exchange() {
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "aaaa"), ("b.txt", "bbbb")]);
    let copy = store.create("main");
    assert_eq!(saved_reads(&mut store, copy), 0, "the record holds");
    let at_name = loom_vcs_core::wc::disk::DiskBackend::path_of(&store.lane(copy).place).unwrap();
    let _writer = on_disk::Holder::start("write", &at_name.join("a.txt"), &["mmmm"]);
    store.edit_change("b.txt", "moved");

    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Act);
    let paused = run.pause();
    let next = store.lane(copy).pending.unwrap().next.unwrap().binding;
    let saved = store.change_file("a.txt");
    assert_eq!(store.read_generation(&next, "a.txt"), saved, "written from the target, never the clone");
    store.lanes().resume(paused).finish().unwrap();
    assert_eq!(store.change_file("a.txt").as_deref(), Some("mmmm"));
    assert_eq!(store.read(copy, "b.txt").as_deref(), Some("moved"));
}

/// A save reads a retired generation while the operation's look sees a process holding it, and once more after the
/// last one lets go, so what a save costs follows what is in use, not how many generations the copy has had.
#[cfg(unix)]
#[test]
fn a_save_reads_a_retired_generation_only_while_a_process_holds_it_and_once_after() {
    use loom_vcs_core::lanes::backend::CopyBackend as _;
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    let mut retired = vec![];
    for text in ["2", "3", "4"] {
        retired.push(store.lane(copy).live.unwrap().binding);
        store.move_change(&[("a.txt", text)]);
        store.lanes().update(copy).unwrap();
    }
    let listed = |store: &mut Store<on_disk::Directory>| {
        store.backend.look(&place).unwrap();
        store.backend.looked(&place).unwrap();
        store.backend.written(&place).unwrap().len()
    };
    assert_eq!(listed(&mut store), 0, "each was read once after it retired, and no process holds any");

    store.outside.hold(&retired[0], HeldBy::CurrentDirectory).unwrap();
    assert_eq!(listed(&mut store), 1, "a process holds it");
    store.lanes().update(copy).unwrap();
    assert_eq!(listed(&mut store), 1, "still held after a save read it");
    store.outside.release(&retired[0]).unwrap();
    assert_eq!(listed(&mut store), 1, "read once more after its last holder left");
    store.lanes().update(copy).unwrap();
    assert_eq!(listed(&mut store), 0);
}

/// Only a capture's mark lets a save skip a generation, so every retired generation is read once more when the marks
/// are lost: a stats directory removed while the area is open, or its marks removed by hand.
#[cfg(unix)]
#[test]
fn a_lost_watch_directory_lists_every_retired_generation_once() {
    use loom_vcs_core::lanes::backend::CopyBackend as _;
    use loom_vcs_core::wc::disk::DiskBackend;
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    for text in ["2", "3"] {
        store.move_change(&[("a.txt", text)]);
        store.lanes().update(copy).unwrap();
    }
    let listed = |store: &mut Store<on_disk::Directory>| {
        store.backend.look(&place).unwrap();
        store.backend.looked(&place).unwrap();
        store.backend.written(&place).unwrap().len()
    };
    assert_eq!(listed(&mut store), 0, "each was read once after it retired");
    let stats = DiskBackend::prune_path(&place).unwrap().with_file_name("stats");

    std::fs::remove_dir_all(&stats).unwrap();
    assert_eq!(listed(&mut store), 2, "the directory went while the area was open");
    store.lanes().update(copy).unwrap();
    assert_eq!(listed(&mut store), 0, "listed once");

    for mark in
        std::fs::read_dir(&stats).unwrap().flatten().filter(|e| e.path().extension() == Some("captured".as_ref()))
    {
        std::fs::remove_file(mark.path()).unwrap();
    }
    assert_eq!(listed(&mut store), 2, "the marks went: an update with nothing new retired none");
    store.lanes().update(copy).unwrap();
    assert_eq!(listed(&mut store), 0, "listed once");
}

/// Nothing vouches for a generation from missing evidence: a look made while the build log was gone and the watches
/// were lost lists nothing, and once the log is back, every retired generation is read once more.
#[cfg(unix)]
#[test]
fn watches_lost_while_the_build_log_was_gone_list_every_retired_generation_once_it_is_back() {
    use loom_vcs_core::lanes::backend::CopyBackend as _;
    use loom_vcs_core::wc::disk::DiskBackend;
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    for text in ["2", "3"] {
        store.move_change(&[("a.txt", text)]);
        store.lanes().update(copy).unwrap();
    }
    let listed = |store: &mut Store<on_disk::Directory>| {
        store.backend.look(&place).unwrap();
        store.backend.looked(&place).unwrap();
        store.backend.written(&place).unwrap().len()
    };
    assert_eq!(listed(&mut store), 0, "each was read once after it retired");
    let area = DiskBackend::prune_path(&place).unwrap().parent().unwrap().to_path_buf();
    let (log, away) = (area.join("builds.log"), area.join("builds.log.away"));

    std::fs::remove_dir_all(area.join("stats")).unwrap();
    std::fs::rename(&log, &away).unwrap();
    assert_eq!(listed(&mut store), 0, "no build log names a generation");
    std::fs::rename(&away, &log).unwrap();
    assert_eq!(listed(&mut store), 2, "the watches were never known whole");
}

/// Loom's own descriptors are never a holder, such as a capture's under a retired generation while the look runs: a
/// retired generation's watch ends at the first update after its last other holder left, and an update with nothing
/// new saves once and reads nothing, though loom itself has a live file open for writing.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn loom_s_own_descriptors_never_keep_a_generation_watched_or_a_file_read() {
    use loom_vcs_core::lanes::backend::CopyBackend as _;
    use loom_vcs_core::wc::disk::DiskBackend;
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    store.outside.hold(&old, HeldBy::CurrentDirectory).unwrap();
    store.move_change(&[("a.txt", "3")]);
    store.lanes().update(copy).unwrap();
    assert_eq!(store.backend.written(&place).unwrap().len(), 1, "watched while another process holds it");
    store.outside.release(&old).unwrap();
    let slot = store.retired(copy).into_iter().find(|r| r.generation.binding == old).unwrap().slot;
    let _reading = std::fs::File::open(DiskBackend::slot_path(&place, slot).unwrap().join("a.txt")).unwrap();
    let live = DiskBackend::path_of(&place).unwrap().join("a.txt");
    let _writing = std::fs::OpenOptions::new().append(true).open(live).unwrap();

    store.lanes().update(copy).unwrap();
    assert_eq!(store.backend.written(&place).unwrap(), vec![], "its watch ended at the first update after");
    assert_eq!(saved_reads(&mut store, copy), 0, "one save, and the record holds");
}

/// A process that writes into a retired generation and lets go before the next save is not seen by that save: the
/// write waits in the generation, and the prune saves it into the change before freeing it.
#[cfg(unix)]
#[test]
fn a_write_by_a_process_gone_before_the_save_is_saved_by_the_prune() {
    use loom_vcs_core::lanes::engine::{Disposition, PruneOptions, prune};
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();

    store.lanes().update(copy).unwrap();
    assert_eq!(store.change_file("late.txt"), None, "no save read the generation");
    let report = prune(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
    assert_eq!(report.generations[0].disposition, Disposition::Freed, "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
}

/// A prune area another user could reach, or that is no longer the one loom made, takes no generation: the prune keeps
/// it and says why, and frees it once the area is safe again.
#[cfg(unix)]
#[test]
fn a_prune_area_that_is_not_loom_s_own_keeps_every_generation() {
    use std::os::unix::fs::PermissionsExt as _;

    use loom_vcs_core::lanes::engine::{Disposition, Kept, PruneOptions, prune};
    use loom_vcs_core::wc::disk::DiskBackend;
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let area = DiskBackend::prune_path(&store.lane(copy).place).unwrap();
    let prune_once = |store: &mut Store<on_disk::Directory>| {
        let report = prune(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
        report.generations[0].disposition.clone()
    };

    std::fs::set_permissions(&area, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(prune_once(&mut store), Disposition::Kept(Kept::PruneAreaUnsafe), "open to other users");
    std::fs::set_permissions(&area, std::fs::Permissions::from_mode(0o700)).unwrap();
    let away = area.with_file_name("prune-away");
    std::fs::rename(&area, &away).unwrap();
    std::fs::create_dir(&area).unwrap();
    std::fs::set_permissions(&area, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(prune_once(&mut store), Disposition::Kept(Kept::PruneAreaUnsafe), "another directory at its name");
    assert_eq!(std::fs::read_dir(&away).unwrap().count(), 0, "nothing was moved into the old one");
    std::fs::remove_dir(&area).unwrap();
    std::fs::rename(&away, &area).unwrap();
    assert_eq!(prune_once(&mut store), Disposition::Freed);
}

/// A build clones the live generation, so a tracked file edited after the save, before the build, is in the clone:
/// the build writes the target's version over it, and the edit reaches the change from the generation it was made
/// in. A file the target keeps and nobody touched stays a clone.
#[cfg(unix)]
#[test]
fn a_tracked_file_edited_after_the_save_is_built_from_the_target_not_cloned() {
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1"), ("b.txt", "kept"), ("c.txt", "still")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.edit_change("a.txt", "2");
    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Build);
    outside.write(&old, "b.txt", Some(b"edited")).unwrap();
    run_to(&mut run, Step::Act);
    let paused = run.pause();
    let next = store.lane(copy).pending.unwrap().next.unwrap().binding;
    assert_eq!(store.read_generation(&next, "b.txt").as_deref(), Some("kept"), "written from the target");
    assert_eq!(store.read_generation(&next, "a.txt").as_deref(), Some("2"));
    assert_eq!(store.read_generation(&next, "c.txt").as_deref(), Some("still"));

    store.lanes().resume(paused).finish().unwrap();
    assert_eq!(store.change_file("b.txt").as_deref(), Some("edited"), "saved from the old generation");
    store.lanes().update(copy).unwrap();
    assert_eq!(store.read(copy, "b.txt").as_deref(), Some("edited"));
}

/// An untracked file whose stamps are not older than the volume's stamp taken before the clone may have been cloned
/// mid-write, so the build leaves it out; it reaches the change from the generation it was written in.
#[cfg(unix)]
#[test]
fn an_untracked_file_written_while_the_build_clones_is_left_where_it_was_written() {
    use std::sync::{Arc, Mutex};

    use loom_vcs_core::wc::disk::Time;
    let mut store = Store::<on_disk::Directory>::with(&[("a.txt", "1")]);
    let clock = Arc::new(Mutex::new(Time { sec: 4_102_444_800, nsec: 0 }));
    let stamps = clock.clone();
    store.backend.settings_mut().stamp = Arc::new(move |_| Ok(*stamps.lock().unwrap()));
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);

    let outside = store.outside.clone();
    let mut lanes = store.lanes();
    let mut run = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut run, Step::Build);
    outside.write(&old, "busy.txt", Some(b"mid-write")).unwrap();
    *clock.lock().unwrap() = Time::default();
    run_to(&mut run, Step::Act);
    let paused = run.pause();
    let next = store.lane(copy).pending.unwrap().next.unwrap().binding;
    assert_eq!(store.read_generation(&next, "busy.txt"), None, "not older than the volume's stamp: left out");
    assert_eq!(store.read_generation(&next, "a.txt").as_deref(), Some("2"));
    assert_eq!(store.read_generation(&old, "busy.txt").as_deref(), Some("mid-write"));
    store.lanes().resume(paused).finish().unwrap();
    assert_eq!(store.change_file("busy.txt").as_deref(), Some("mid-write"));
}

/// On the volume's own clock a save reads at most every file, and what was written reaches the change.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn on_the_volumes_own_clock_a_save_reads_at_most_every_file() {
    use loom_vcs_core::wc::disk::Settings;
    let mut store = Store::<on_disk::Directory>::with(&twenty_files());
    store.backend.settings_mut().stamp = Settings::new("copies".into(), "areas".into()).stamp;
    let copy = store.create("main");
    assert!(saved_reads(&mut store, copy) <= 20);
    store.write(copy, "f03.txt", "diff");
    assert!(saved_reads(&mut store, copy) <= 20);
    assert_eq!(store.change_file("f03.txt").as_deref(), Some("diff"));
}

#[cfg(all(unix, feature = "test-fault"))]
fn twenty_files() -> Vec<(&'static str, &'static str)> {
    const NAMES: [&str; 20] = [
        "f00.txt", "f01.txt", "f02.txt", "f03.txt", "f04.txt", "f05.txt", "f06.txt", "f07.txt", "f08.txt", "f09.txt",
        "f10.txt", "f11.txt", "f12.txt", "f13.txt", "f14.txt", "f15.txt", "f16.txt", "f17.txt", "f18.txt", "f19.txt",
    ];
    NAMES.iter().map(|name| (*name, "same")).collect()
}

/// How many files an update's saves opened to read.
#[cfg(all(unix, feature = "test-fault"))]
fn saved_reads(store: &mut Store<on_disk::Directory>, copy: loom_vcs_core::lanes::ids::CopyId) -> usize {
    loom_vcs_core::wc::disk::counting_reads(|| store.lanes().update(copy).unwrap()).1
}

on_both_backends!(
    a_new_copy_shows_its_change_and_an_update_publishes_where_the_change_moved,
    edits_in_the_copy_reach_the_change_before_the_copy_moves_on,
    a_write_right_after_an_update_reaches_the_change,
    an_update_with_nothing_new_publishes_nothing,
    untracked_and_ignored_files_move_to_the_new_generation,
    a_write_through_the_old_generation_during_the_publish_is_carried_and_published,
    late_writes_during_the_chained_update_are_carried_and_reported_as_behind,
    a_chained_update_that_stops_is_reported,
    a_stopped_copy_reports_how_far_behind_its_change_it_is,
    archiving_frees_the_name_for_a_new_copy_and_names_are_unique_by_their_folded_form,
    a_divergent_change_stops_the_copy_and_its_edits_are_kept_whole,
    a_copy_whose_change_was_abandoned_can_still_be_archived,
    a_save_takes_the_publisher_lock_after_three_lost_compares_so_busy_writers_cannot_starve_it,
);
