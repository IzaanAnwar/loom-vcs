//! Pruning and closing when asked: what was read is saved before anything is removed, only what was saved and has not
//! changed since is removed, every run resumes from what it finds, and a close never prunes a copy it did not mean.

use loom_vcs_core::Error;
use loom_vcs_core::lanes::backend::{Capture, CopyBackend, HeldBy, Measure, Moved, PruneCapture};
use loom_vcs_core::lanes::decide::Obstruction;
use loom_vcs_core::lanes::decide::area::AreaEntry;
use loom_vcs_core::lanes::decide::prune::{Left, Location, State as PruneState};
use loom_vcs_core::lanes::engine::{
    ArchiveOutcome, CloseTarget, Disposition, GenerationReport, Kept, Op, PausedPrune, PruneOptions, PruneReport,
    PruneStep, Pruning, Step, Why, close, close_target, costs, prune,
};
use loom_vcs_core::lanes::history::{Edit, File, History, Published};
use loom_vcs_core::lanes::ids::{CopyId, GenId, TreeId};
use loom_vcs_core::lanes::lane::{Binding, Pending, PendingKind, Retired};
use loom_vcs_core::lanes::lane_store::LaneRoot;
use loom_vcs_core::lanes::memory::{Act, During, Outside};
use loom_vcs_core::lanes::trie::NodeStore;

use super::disk::Disk;
use super::fixture::{Store, run_to};

/// A store whose copy has one retired generation, written to since it retired; returns the copy and that generation.
fn retired_one<D: Disk>() -> (Store<D>, CopyId, Binding) {
    let mut store = Store::<D>::with(&[("a.txt", "1"), ("b.txt", "b")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2"), ("b.txt", "b")]);
    store.lanes().update(copy).unwrap();
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();
    (store, copy, old)
}

fn run<D: Disk>(store: &mut Store<D>, copy: CopyId, held: bool) -> PruneReport {
    prune(&mut store.history, &mut store.backend, copy, PruneOptions { held }).unwrap()
}

fn one<D: Disk>(store: &mut Store<D>, copy: CopyId) -> GenerationReport {
    let mut report = run(store, copy, false);
    assert_eq!(report.generations.len(), 1, "{report:?}");
    report.generations.remove(0)
}

fn left_paths(disposition: &Disposition) -> Vec<(String, Left)> {
    match disposition {
        Disposition::Partial { left } => left.clone(),
        other => panic!("not partial: {other:?}"),
    }
}

fn a_generation_is_saved_then_freed_and_its_size_reported<D: Disk>() {
    let (mut store, copy, _) = retired_one::<D>();
    let report = one(&mut store, copy);
    assert_eq!(report.disposition, Disposition::Freed);
    assert!(report.location.starts_with("prune/"), "where it was last: {}", report.location);
    let size = report.size_before.expect("measured before the move");
    assert_eq!(size.bytes.how, D::MEASURE);
    match D::MEASURE {
        Measure::Unshared => assert_eq!(size.bytes.n, 4, "the late write is all it holds over its base"),
        _ => assert!(size.bytes.n >= 4, "it holds at least the late write: {size:?}"),
    }
    assert_eq!(size.shared_names, 0);
    assert_eq!(report.left, None);
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"), "saved before it was removed");
    assert!(store.retired(copy).is_empty());
    store.assert_no_leak(copy);
}

/// Nothing was removed before the first capture, so a file deleted in the generation was deleted by its writer.
fn a_deletion_made_before_the_prune_is_recorded<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    store.outside.write(&old, "b.txt", None).unwrap();
    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    assert_eq!(store.change_file("b.txt"), None);
}

/// A look that could not inspect every process is never taken as "nobody holds it": the generation is kept and its
/// holders reported as unknown, unless held is given.
#[test]
fn a_generation_whose_holders_could_not_all_be_seen_is_kept_unless_held_is_given() {
    let (mut store, copy, old) = retired_one::<Outside>();
    store.outside.hide_holders(&old).unwrap();
    let report = one(&mut store, copy);
    assert_eq!(report.disposition, Disposition::Kept(Kept::HoldersUnknown));
    assert!(report.holders.seen.is_empty() && !report.holders.complete, "{report:?}");
    assert_eq!(store.retired(copy).len(), 1);

    let report = run(&mut store, copy, true);
    assert_eq!(report.generations[0].disposition, Disposition::Freed, "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
}

fn a_generation_a_process_uses_is_skipped_unless_held_is_given<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    store.outside.hold(&old, HeldBy::CurrentDirectory).unwrap();
    let report = one(&mut store, copy);
    assert_eq!(report.disposition, Disposition::Kept(Kept::HeldBy));
    assert_eq!(report.holders.seen.len(), 1);
    if D::SEES_EVERY_PROCESS {
        assert!(report.holders.complete);
    }
    assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("late"), "the holder still reads its files");

    let report = run(&mut store, copy, true).generations.remove(0);
    assert_eq!(report.disposition, Disposition::Freed);
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
}

/// A process that starts using the generation after the first holder scan may write in a way that leaves ctime as it
/// was, through a dirty shared mapping or a descriptor that asked for no time updates, which the walk's ctime check
/// cannot see. A second scan just before the walk keeps the generation whole when it sees one.
fn a_generation_a_process_starts_using_before_the_walk_is_kept_whole<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    let paused = prune_to(&mut store, copy, PruneStep::Remove);
    store.outside.hold(&old, HeldBy::Mapping).unwrap();

    let report = resume(&mut store, paused).finish().unwrap().generations.remove(0);
    assert_eq!(report.disposition, Disposition::Kept(Kept::HeldBy), "{report:?}");
    assert_eq!(report.holders.seen.len(), 1, "{report:?}");
    assert_eq!(report.holders.seen[0].how, HeldBy::Mapping, "{report:?}");
    assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("late"), "nothing was removed");
    assert_eq!(store.read_generation(&old, "b.txt").as_deref(), Some("b"), "nothing was removed");

    let report = run(&mut store, copy, true).generations.remove(0);
    assert_eq!(report.disposition, Disposition::Freed, "--held frees it anyway");
}

/// A write that lands while the generation is read leaves that file for the next run, which saves the new bytes. What
/// the read saw of it may be torn, so the change does not take it.
#[test]
fn a_file_written_during_the_read_is_left_and_saved_by_the_next_run() {
    let (mut store, copy, old) = retired_one::<Outside>();
    store.outside.write_during(During::Read, &old, "late.txt", Some(b"later"));
    let report = one(&mut store, copy);
    assert_eq!(left_paths(&report.disposition), [("late.txt".to_string(), Left::Unstable)]);
    assert_eq!(store.change_file("late.txt"), None, "a read that was not admitted is not saved");
    assert_eq!(report.left.map(|left| left.bytes.n), Some(5));
    assert_eq!(store.retired(copy)[0].prune, PruneState::Removing);

    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    assert_eq!(store.change_file("late.txt").as_deref(), Some("later"));
}

/// Between the capture and the removal a writer changes a saved file and makes a new one: both stay, and the next
/// run saves both before removing them.
#[test]
fn files_changed_or_made_after_the_capture_are_left_and_saved_by_the_next_run() {
    let (mut store, copy, old) = retired_one::<Outside>();
    store.outside.write_during(During::Walk, &old, "late.txt", Some(b"changed"));
    store.outside.write_during(During::Walk, &old, "new.txt", Some(b"new"));
    let mut left = left_paths(&one(&mut store, copy).disposition);
    left.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        left,
        [("late.txt".to_string(), Left::ChangedAfterCapture), ("new.txt".to_string(), Left::UnknownIdentity)]
    );

    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    assert_eq!(store.change_file("late.txt").as_deref(), Some("changed"));
    assert_eq!(store.change_file("new.txt").as_deref(), Some("new"));
}

/// Once removal began, a file missing from the generation may be one the prune removed: no later capture, by a prune
/// or by a lane operation, records it as deleted.
#[test]
fn no_capture_after_removal_began_records_a_removed_file_as_deleted() {
    let (mut store, copy, old) = retired_one::<Outside>();
    store.outside.write_during(During::Walk, &old, "late.txt", Some(b"changed"));
    assert!(matches!(one(&mut store, copy).disposition, Disposition::Partial { .. }));
    store.outside.write(&old, "more.txt", Some(b"more")).unwrap();

    store.move_change(&[("a.txt", "3"), ("b.txt", "b"), ("late.txt", "changed")]);
    store.lanes().update(copy).unwrap();
    assert_eq!(store.change_file("b.txt").as_deref(), Some("b"), "the lane operation's capture deleted nothing");
    assert_eq!(store.change_file("more.txt").as_deref(), Some("more"), "and still saved what was written");

    let report = run(&mut store, copy, false);
    assert!(report.generations.iter().all(|g| g.disposition == Disposition::Freed), "{report:?}");
    assert_eq!(store.change_file("b.txt").as_deref(), Some("b"));
}

fn an_unreadable_file_is_left_and_named_and_the_rest_is_freed<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    store.outside.make_unreadable(&old, "late.txt").unwrap();
    for _ in 0..2 {
        let report = one(&mut store, copy);
        assert_eq!(left_paths(&report.disposition), [("late.txt".to_string(), Left::Unreadable)]);
    }
    assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("late"), "never removed");
    assert_eq!(store.change_file("late.txt"), None, "bytes no read could open are not saved");
    assert_eq!(store.retired(copy)[0].prune, PruneState::Removing, "the record stays while anything is left");
}

/// A file carried into a generation at its build is judged like any other: unreadable, it is left.
fn a_carried_file_that_cannot_be_read_is_left<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    store.ignore("notes/");
    let copy = store.create("main");
    store.write(copy, "notes/n.txt", "mine");
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let carried = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "3")]);
    store.lanes().update(copy).unwrap();
    store.outside.make_unreadable(&carried, "notes/n.txt").unwrap();

    let report = run(&mut store, copy, false);
    let unreadable = ("notes/n.txt".to_string(), Left::Unreadable);
    let left_it = report
        .generations
        .iter()
        .any(|g| matches!(&g.disposition, Disposition::Partial { left } if left.contains(&unreadable)));
    assert!(left_it, "the carried file is left, with why: {report:?}");
    assert_eq!(store.read_generation(&carried, "notes/n.txt").as_deref(), Some("mine"));
}

/// Another process puts its own entry in the slot between the look and the move: loom moves it, sees by identity
/// that it is not the generation, and puts it back.
#[test]
fn something_else_moved_from_the_slot_is_put_back_and_reported() {
    let (mut store, copy, _) = retired_one::<Outside>();
    let place = store.lane(copy).place;
    let slot = store.retired(copy)[0].slot;
    let files = vec![("theirs.txt".to_string(), b"theirs".as_slice().into())];
    store.outside.during(During::Move, Act::ReplaceSlot { place: place.clone(), generation: slot, files });
    let report = one(&mut store, copy);
    let Disposition::Kept(Kept::IdentityMismatch { at: None, .. }) = report.disposition else { panic!("{report:?}") };
    let in_slot = store
        .backend
        .area(&place)
        .unwrap()
        .into_iter()
        .any(|item| matches!(item.entry, AreaEntry::Slot { generation, .. } if generation == slot));
    assert!(in_slot, "the other process's entry is back in the slot");
}

/// A third entry takes the slot while loom moves back the one it moved by mistake: that one stays in the prune area,
/// named in the report, and every later run reports it and touches nothing of it.
#[test]
fn something_else_that_cannot_be_put_back_is_left_in_the_prune_area_and_reported() {
    let (mut store, copy, _) = retired_one::<Outside>();
    let place = store.lane(copy).place;
    let slot = store.retired(copy)[0].slot;
    let theirs = vec![("theirs.txt".to_string(), b"theirs".as_slice().into())];
    let third = vec![("third.txt".to_string(), b"third".as_slice().into())];
    store.outside.during(During::Move, Act::ReplaceSlot { place: place.clone(), generation: slot, files: theirs });
    store.outside.during(During::MoveBack, Act::ReplaceSlot { place: place.clone(), generation: slot, files: third });
    let report = one(&mut store, copy);
    let Disposition::Kept(Kept::IdentityMismatch { found, at: Some(at) }) = report.disposition else {
        panic!("{report:?}")
    };
    assert!(at.starts_with("prune/"), "{at}");

    let next = run(&mut store, copy, false);
    let stranded = next.found.iter().find(|entry| entry.binding == found).expect("reported by the next run");
    assert_eq!((stranded.at, &stranded.backup), (AreaEntry::Prune, &None));
    assert_eq!(store.read_generation(&found, "theirs.txt").as_deref(), Some("theirs"), "never touched");
}

/// A run stopped after it moved something else out of the slot by mistake, and before it moved it back, leaves it in
/// the prune area: the next run reports it and touches nothing of it.
#[test]
fn something_else_a_stopped_run_moved_is_reported_by_the_next_run_and_never_touched() {
    let (mut store, copy, _) = retired_one::<Outside>();
    let place = store.lane(copy).place;
    let slot = store.retired(copy)[0].slot;
    let theirs = vec![("theirs.txt".to_string(), b"theirs".as_slice().into())];
    store.outside.during(During::Move, Act::ReplaceSlot { place: place.clone(), generation: slot, files: theirs });
    store.outside.during(During::MoveBack, Act::Stop);
    let stopped = prune(&mut store.history, &mut store.backend, copy, PruneOptions::default());
    assert!(stopped.is_err(), "stopped before the move back");

    let next = run(&mut store, copy, false);
    let stranded = next.found.iter().find(|entry| entry.at == AreaEntry::Prune);
    let stranded = stranded.unwrap_or_else(|| panic!("reported by the next run: {next:?}"));
    assert_eq!(stranded.backup, None, "only reported: a person decides what it is");
    assert_eq!(store.read_generation(&stranded.binding, "theirs.txt").as_deref(), Some("theirs"), "never touched");
}

fn a_generation_moved_away_is_reported_missing_and_its_record_removed<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    let place = store.lane(copy).place;
    assert!(store.outside.move_away(&place, &old).unwrap());
    let report = one(&mut store, copy);
    assert_eq!(report.disposition, Disposition::Missing { state: PruneState::Retired });
    assert!(store.retired(copy).is_empty());
    assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("late"), "loom touched nothing of it");
}

/// A generation pruned as missing that comes back into the slot it was built in is no longer loom's: the next
/// operation backs it up and records it as foreign, and nothing records it as a build of loom's.
fn a_generation_pruned_as_missing_that_comes_back_is_foreign<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    let place = store.lane(copy).place;
    let built_in = store.retired(copy)[0].generation.id;
    assert!(store.outside.move_away(&place, &old).unwrap());
    assert!(matches!(one(&mut store, copy).disposition, Disposition::Missing { .. }));

    store.outside.put_in_slot(&place, built_in, &old).unwrap();
    let report = store.lanes().update(copy).unwrap();
    let found = report.found.iter().find(|f| store.backend.same_entry(&f.binding, &old).unwrap());
    assert!(found.is_some_and(|f| f.backup.is_some()), "{report:?}");
    assert!(report.backups.iter().any(|b| b.why == Why::Foreign), "{report:?}");
    assert!(store.retired(copy).is_empty(), "never recorded as loom's: {:?}", store.retired(copy));
}

/// A generation another process moves out of the prune area during a run is kept from then on, wherever it went, and
/// the run says so: it is never reported freed, and the next run reports it missing.
fn a_generation_moved_out_during_the_run_is_kept_and_never_reported_freed<D: Disk>() {
    use PruneStep::*;
    for step in [Fence, Capture, Commit, Remove, RemoveRoot] {
        let (mut store, copy, old) = retired_one::<D>();
        let place = store.lane(copy).place;
        let paused = prune_to(&mut store, copy, step);
        assert!(store.outside.move_away(&place, &old).unwrap(), "{step:?}");
        let report = resume(&mut store, paused).finish().unwrap();
        assert_eq!(report.generations[0].disposition, Disposition::Kept(Kept::MovedOut), "{step:?}");
        let walked = step == RemoveRoot;
        assert_eq!(store.read_generation(&old, "late.txt").is_some(), !walked, "{step:?}: removed after it left");
        assert!(matches!(one(&mut store, copy).disposition, Disposition::Missing { .. }), "{step:?}");
    }
}

/// A run lets go of a generation's root when it is done with it, however it ended, and loom is never a holder of what
/// it opened: after a run that left the generation partly removed, the same process sees no process holding it, and
/// the next run frees it.
fn a_later_look_in_the_same_process_sees_no_holder_of_a_root_an_earlier_run_kept<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    let paused = prune_to(&mut store, copy, PruneStep::Remove);
    store.outside.write(&old, "new.txt", Some(b"new")).unwrap();
    let report = resume(&mut store, paused).finish().unwrap();
    assert_eq!(left_paths(&report.generations[0].disposition), vec![("new.txt".to_string(), Left::UnknownIdentity)]);

    let generation = store.retired(copy).remove(0).generation;
    let reach = loom_vcs_core::lanes::decide::locality::Reach::Lease;
    assert_eq!(store.backend.holders(&generation, &reach).unwrap().seen, vec![], "loom holds nothing of it");
    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    assert_eq!(store.change_file("new.txt").as_deref(), Some("new"));
}

/// The holder scan names processes by path, so the root is looked for at its name only once the scan is done: a root
/// another process moves during the scan, into a free slot or to the copy's name, is kept, and nothing is removed from
/// where it went.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn a_root_moved_during_the_holder_scan_is_kept_and_nothing_is_removed_where_it_went() {
    use loom_vcs_core::wc::disk::{DiskBackend, points};
    for to_the_name in [false, true] {
        let (mut store, copy, _) = retired_one::<crate::on_disk::Directory>();
        let place = store.lane(copy).place;
        let paused = prune_to(&mut store, copy, PruneStep::Remove);
        let root = std::fs::read_dir(DiskBackend::prune_path(&place).unwrap()).unwrap().next().unwrap().unwrap().path();
        let to = if to_the_name {
            let name = DiskBackend::path_of(&place).unwrap();
            std::fs::rename(&name, name.with_extension("taken")).unwrap();
            name
        } else {
            DiskBackend::slot_path(&place, GenId(99)).unwrap()
        };
        let mut moving = Some((root, to.clone()));
        let act = move |_: &str| {
            if let Some((root, to)) = moving.take() {
                std::fs::rename(root, to).unwrap();
            }
        };
        let mut pruning = resume(&mut store, paused);
        points::acting_at(points::PRUNE_SCANNED, act, || pruning.step().unwrap());
        let disposition = pruning.report().generations[0].disposition.clone();
        drop(pruning);

        assert_eq!(disposition, Disposition::Kept(Kept::MovedOut), "moved to the name: {to_the_name}");
        for (path, text) in [("a.txt", "1"), ("b.txt", "b"), ("late.txt", "late")] {
            let kept = std::fs::read_to_string(to.join(path)).ok();
            assert_eq!(kept.as_deref(), Some(text), "{path}, moved to the name: {to_the_name}");
        }
    }
}

/// A process the holder scan cannot inspect, here one that made itself non-dumpable, writes through its mapping of a
/// retired generation's file after the prune's capture, to a page it already dirtied, which moves no stamp. The write
/// is never lost: once that process has gone and the prunes have run, it is in the change, in a backup or on disk.
#[cfg(all(target_os = "linux", feature = "test-fault"))]
#[test]
fn a_write_after_the_capture_by_a_process_the_scan_cannot_inspect_is_never_lost() {
    a_hidden_write_after_the_capture_is_never_lost(true);
}

/// As above on a volume that grants no leases, where nothing proves a file unused on Linux: every retired generation
/// is kept whole, with the reason, and nothing is set aside.
#[cfg(all(target_os = "linux", feature = "test-fault"))]
#[test]
fn a_hidden_write_after_the_capture_is_never_lost_where_the_volume_grants_no_leases() {
    a_hidden_write_after_the_capture_is_never_lost(false);
}

#[cfg(all(target_os = "linux", feature = "test-fault"))]
fn a_hidden_write_after_the_capture_is_never_lost(leases: bool) {
    use loom_vcs_core::wc::disk::DiskBackend;

    let mut store = Store::<crate::on_disk::Directory>::with(&[("a.txt", "1"), ("m.txt", "mmmm")]);
    store.backend.settings_mut().leases = std::sync::Arc::new(move |_| Ok(leases));
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2"), ("m.txt", "mmmm")]);
    store.lanes().update(copy).unwrap();
    let place = store.lane(copy).place;
    let slot = store.retired(copy)[0].slot;
    let file = DiskBackend::slot_path(&place, slot).unwrap().join("m.txt");
    let mut holder = crate::on_disk::Holder::start("hidden", &file, &["cccc"]);
    if !leases {
        use loom_vcs_core::lanes::decide::locality::Why;
        let kept = run(&mut store, copy, false);
        let generation = &kept.generations[0];
        let Disposition::Kept(Kept::Unproven(unproven)) = &generation.disposition else { panic!("{kept:?}") };
        assert_eq!(unproven.why, Why::NoLeases);
        assert!(set_aside(&place).is_empty(), "nothing is set aside where nothing proves it unused");
        assert!(
            run(&mut store, copy, true).generations[0].disposition == generation.disposition,
            "--held changes nothing"
        );
        holder.write("dddd");
        drop(holder);
        for _ in 0..3 {
            run(&mut store, copy, false);
        }
        assert!(saved_or_kept(&store, &place, "m.txt", b"dddd"), "the write was lost");
        return;
    }

    let paused = prune_to(&mut store, copy, PruneStep::Remove);
    assert_eq!(store.change_file("m.txt").as_deref(), Some("cccc"), "the capture read the first write");
    holder.write("dddd");
    resume(&mut store, paused).finish().unwrap();
    let while_held = run(&mut store, copy, false);
    assert!(while_held.set_aside.backups.is_empty(), "nothing is read as unused while the holder maps it");
    drop(holder);
    for _ in 0..3 {
        run(&mut store, copy, false);
    }
    assert!(saved_or_kept(&store, &place, "m.txt", b"dddd"), "the write after the capture was lost");
}

/// Whether `bytes` are in the change at `path`, in a backup at `path`, or still in a file anywhere in the copy's area.
#[cfg(unix)]
fn saved_or_kept(store: &Store<crate::on_disk::Directory>, place: &Binding, path: &str, bytes: &[u8]) -> bool {
    fn on_disk(dir: &std::path::Path, bytes: &[u8]) -> bool {
        std::fs::read_dir(dir).unwrap().flatten().any(|entry| {
            let kind = entry.file_type().unwrap();
            (kind.is_dir() && on_disk(&entry.path(), bytes))
                || (kind.is_file() && std::fs::read(entry.path()).unwrap() == bytes)
        })
    }
    let trees = store.history.trees();
    let in_change = store.change_file(path).is_some_and(|text| text.as_bytes() == bytes);
    let backed_up =
        store.history.backups().iter().any(|t| trees.file(t, path).unwrap().is_some_and(|f| &f.bytes[..] == bytes));
    let area = loom_vcs_core::wc::disk::DiskBackend::prune_path(place).unwrap();
    in_change || backed_up || on_disk(area.parent().unwrap(), bytes)
}

/// The set-aside files of a freed generation, as paths, with their bytes.
#[cfg(unix)]
fn set_aside(place: &Binding) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let freeing = loom_vcs_core::wc::disk::DiskBackend::freeing_path(place).unwrap();
    let entries = std::fs::read_dir(freeing).unwrap().flatten().map(|entry| entry.path());
    entries.map(|path| (path.clone(), std::fs::read(&path).unwrap_or_default())).collect()
}

/// A file that a process which let go before the next run wrote after it was set aside is backed up before it is
/// freed, and the run after frees it.
#[cfg(unix)]
#[test]
fn a_file_written_between_two_prunes_is_backed_up_before_it_is_freed() {
    let (mut store, copy, _) = retired_one::<crate::on_disk::Directory>();
    let place = store.lane(copy).place;
    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    let (late, _) = set_aside(&place).into_iter().find(|(_, bytes)| bytes == b"late").expect("late.txt is set aside");
    std::fs::write(&late, b"later").unwrap();

    let second = run(&mut store, copy, false);
    let trees = store.history.trees();
    let held = |b: &loom_vcs_core::lanes::engine::Backup| {
        b.why == Why::SetAside && trees.file(&b.tree, "late.txt").unwrap().is_some_and(|f| &*f.bytes == b"later")
    };
    assert!(second.set_aside.backups.iter().any(held), "the bytes that moved are backed up: {second:?}");
    assert_eq!(set_aside(&place).len(), 1, "the unchanged files are freed and the written one waits");
    assert_eq!(second.set_aside.waiting, 5);

    let third = run(&mut store, copy, false);
    assert!(third.set_aside.backups.is_empty(), "{third:?}");
    assert_eq!(set_aside(&place), vec![], "freed once its bytes are saved");
}

/// A program that embeds loom shares its process, so no holder scan sees what it holds: the lease does. A file it
/// holds open for writing is never freed while it does, and what it wrote is backed up once it lets go.
#[cfg(unix)]
#[test]
fn a_file_the_embedding_program_holds_open_for_writing_is_never_freed_while_it_does() {
    use std::io::Write as _;

    let (mut store, copy, old) = retired_one::<crate::on_disk::Directory>();
    let place = store.lane(copy).place;
    let leases = store.backend.frees_by_lease(&place).unwrap();
    let path = store.outside.generation(&old).join("late.txt");
    let mut held = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);

    let while_held = run(&mut store, copy, false);
    if !leases {
        // Without leases nothing sees what loom's own process holds, as the contract states.
        assert_eq!(set_aside(&place), vec![], "{while_held:?}");
        return;
    }
    assert!(while_held.set_aside.left.iter().any(|(_, why)| *why == Left::InUse), "{while_held:?}");
    assert!(set_aside(&place).iter().any(|(_, bytes)| bytes == b"late"), "kept while it is held, saved bytes and all");
    held.write_all(b"LATE").unwrap();
    drop(held);
    for _ in 0..2 {
        run(&mut store, copy, false);
    }
    assert_eq!(set_aside(&place), vec![], "freed once let go and saved");
    assert!(saved_or_kept(&store, &place, "late.txt", b"LATE"), "what it wrote is backed up");
}

/// A file opened for writing between the walk's last check of it and its rename is set aside with that descriptor
/// open, so the lease is refused and the file kept until the writer lets go, and what it wrote then is saved.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn a_file_opened_for_writing_as_it_is_set_aside_is_kept_while_it_is_open() {
    use std::cell::RefCell;
    use std::io::Write as _;
    use std::rc::Rc;

    use loom_vcs_core::wc::disk::points;

    let (mut store, copy, old) = retired_one::<crate::on_disk::Directory>();
    let place = store.lane(copy).place;
    let leases = store.backend.frees_by_lease(&place).unwrap();
    let held: Rc<RefCell<Option<std::fs::File>>> = Rc::default();
    let (outside, opener) = (store.outside.clone(), held.clone());
    let open = move |path: &str| {
        if path == "late.txt" {
            let at = outside.generation(&old).join(path);
            *opener.borrow_mut() = Some(std::fs::OpenOptions::new().write(true).open(at).unwrap());
        }
    };
    points::acting_at(points::PRUNE_SET_ASIDE, open, || run(&mut store, copy, false));
    let mut held = held.take().expect("the walk reached the file");

    let while_open = run(&mut store, copy, false);
    if !leases {
        // Without leases nothing sees what loom's own process holds, as the contract states.
        assert_eq!(set_aside(&place), vec![], "{while_open:?}");
        return;
    }
    assert!(while_open.set_aside.left.iter().any(|(_, why)| *why == Left::InUse), "{while_open:?}");
    held.write_all(b"LATE").unwrap();
    drop(held);
    for _ in 0..2 {
        run(&mut store, copy, false);
    }
    assert!(saved_or_kept(&store, &place, "late.txt", b"LATE"), "what it wrote is saved");
}

/// A tracked file under a declared cache is not cache: it takes the per-file path, so a write through a mapping after
/// the capture keeps it until those bytes are saved.
#[cfg(unix)]
#[test]
fn a_tracked_file_under_a_declared_cache_written_through_a_mapping_after_the_capture_is_kept() {
    let mut store = Store::<crate::on_disk::Directory>::with(&[("a.txt", "1"), ("target/keep.txt", "kkkk")]);
    store.cache("target");
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2"), ("target/keep.txt", "kkkk")]);
    store.lanes().update(copy).unwrap();
    let place = store.lane(copy).place;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(store.outside.generation(&old).join("target/keep.txt"))
        .unwrap();
    let mapping = crate::on_disk::SharedMapping::of(&file, 4);
    drop(file);
    // A page already dirty takes the later write without a fault, so no stamp moves.
    mapping.write(b"vvvv");

    let paused = prune_to(&mut store, copy, PruneStep::Remove);
    assert_eq!(store.change_file("target/keep.txt").as_deref(), Some("vvvv"));
    mapping.write(b"wwww");
    resume(&mut store, paused).finish().unwrap();
    // Where the fence wrote the page back, the write faulted and moved ctime, so the walk left the file and this run
    // saves it; where nothing moved, it was set aside, and freeing leaves it while it is mapped.
    run(&mut store, copy, false);
    drop(mapping);
    for _ in 0..2 {
        run(&mut store, copy, false);
    }
    assert!(saved_or_kept(&store, &place, "target/keep.txt", b"wwww"), "the mapped write was lost");
}

/// A directory under a declared cache that holds nothing but cache is set aside whole by one rename, unread, and the
/// next run removes its tree.
#[cfg(unix)]
#[test]
fn a_cache_only_directory_is_set_aside_whole_and_its_tree_removed_by_the_next_run() {
    let mut store = Store::<crate::on_disk::Directory>::with(&[("a.txt", "1")]);
    store.cache("target");
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    let target = store.outside.generation(&old).join("target");
    for dir in 0..20 {
        std::fs::create_dir_all(target.join(format!("d{dir}"))).unwrap();
        for file in 0..500 {
            std::fs::write(target.join(format!("d{dir}/f{file}.o")), b"o").unwrap();
        }
    }
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let place = store.lane(copy).place;

    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    let dirs: Vec<_> = set_aside(&place).into_iter().filter(|(path, _)| path.is_dir()).collect();
    assert_eq!(dirs.len(), 1, "target/ is set aside as one directory");
    let count = walkdir_count(&dirs[0].0);
    assert_eq!(count, 10_020, "with every file and directory in it");
    run(&mut store, copy, false);
    assert_eq!(set_aside(&place), vec![], "the next run removes its tree");
}

/// The facts of a local volume on this platform, which `shared` turns into a FUSE one, as a VM host's share is, or
/// `exported` into one this machine exports.
#[cfg(unix)]
fn volume(
    shared: std::sync::Arc<std::sync::atomic::AtomicBool>,
    exported: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> loom_vcs_core::wc::disk::Volume {
    use std::sync::atomic::Ordering::SeqCst;

    use loom_vcs_core::lanes::decide::locality::{Export, Platform, VolumeFacts};
    std::sync::Arc::new(move |_: std::os::fd::BorrowedFd<'_>, _: &std::path::Path| {
        let mac = cfg!(target_os = "macos");
        let (magic, type_name) = match (shared.load(SeqCst), mac) {
            (true, true) => (0, "macfuse"),
            (true, false) => (0x6573_5546, "virtiofs"),
            (false, true) => (0, "apfs"),
            (false, false) => (0xEF53, "ext4"),
        };
        Ok(VolumeFacts {
            platform: if mac { Platform::MacOs } else { Platform::Linux },
            magic,
            type_name: type_name.into(),
            mnt_local: true,
            from_disk: true,
            exported: exported.load(SeqCst).then_some(Export::Nfs),
            leases: false,
            volume: format!("{type_name} share at /workspace"),
        })
    })
}

/// Where nothing proves a file unused, as in a folder a VM host shares in, a prune keeps every retired generation
/// whole and sets nothing aside, `--held` included; making the copy there says so at once, and each report names the
/// volume, the reason and what is kept.
#[cfg(unix)]
#[test]
fn a_prune_keeps_every_generation_whole_where_nothing_proves_a_file_unused() {
    use loom_vcs_core::lanes::decide::locality::Why;
    let shared = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut store = Store::<crate::on_disk::Directory>::with(&[("a.txt", "1")]);
    store.backend.settings_mut().volume = volume(shared, std::sync::Arc::default());
    let change = store.change.clone();
    let (copy, made) = store.lanes().create("main", &change).unwrap();
    let said = made.unproven.expect("making a copy there says nothing proves a file unused").to_string();
    assert!(said.contains(" share at /workspace: it is a FUSE file system"), "{said}");
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let place = store.lane(copy).place;

    for held in [false, true] {
        let report = run(&mut store, copy, held);
        let generation = &report.generations[0];
        let Disposition::Kept(Kept::Unproven(unproven)) = &generation.disposition else { panic!("{report:?}") };
        assert_eq!(unproven.why, Why::Fuse);
        assert!(generation.size_before.is_some(), "the report says what is kept: {report:?}");
        assert!(set_aside(&place).is_empty(), "nothing is set aside");
    }
    assert_eq!(store.retired(copy).len(), 1, "the generation stays");
}

/// Exports are read at every run: entries set aside while the volume was local are kept once this machine exports
/// it, and a kept entry written after it was set aside is named by its path, so a late write is never unseen.
#[cfg(unix)]
#[test]
fn entries_set_aside_while_the_volume_was_local_are_kept_once_it_is_exported() {
    use loom_vcs_core::lanes::decide::locality::{Export, Why};
    let exported = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (mut store, copy, _) = retired_one::<crate::on_disk::Directory>();
    store.backend.settings_mut().volume = volume(std::sync::Arc::default(), exported.clone());
    let place = store.lane(copy).place;
    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    let (late, _) = set_aside(&place).into_iter().find(|(_, bytes)| bytes == b"late").expect("late.txt is set aside");

    exported.store(true, std::sync::atomic::Ordering::SeqCst);
    std::fs::write(&late, b"later").unwrap();
    let kept = run(&mut store, copy, false);
    assert_eq!(kept.set_aside.freed, 0, "{kept:?}");
    assert!(kept.set_aside.left.iter().all(|(_, why)| *why == Left::Unproven), "{kept:?}");
    assert_eq!(kept.set_aside.unproven.as_ref().map(|u| &u.why), Some(&Why::Exported(Export::Nfs)));
    assert_eq!(kept.set_aside.written_after, ["late.txt"], "{kept:?}");
    assert!(set_aside(&place).iter().any(|(_, bytes)| bytes == b"later"), "kept, late write and all");

    exported.store(false, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..2 {
        run(&mut store, copy, false);
    }
    assert_eq!(set_aside(&place), vec![], "freed once the volume is local again");
    assert!(saved_or_kept(&store, &place, "late.txt", b"later"), "the late write is backed up");
}

/// A descriptor a process keeps only as a Mach fileport is a holder, so the scan lists fileports too.
#[cfg(all(target_os = "macos", feature = "test-fault"))]
#[test]
fn a_file_held_only_through_a_fileport_keeps_its_generation() {
    let (mut store, copy, old) = retired_one::<crate::on_disk::Directory>();
    let file = store.outside.generation(&old).join("late.txt");
    let holder = crate::on_disk::Holder::start("fileport", &file, &[]);
    let kept = one(&mut store, copy);
    drop(holder);
    assert_eq!(kept.disposition, Disposition::Kept(Kept::HeldBy), "{kept:?}");
}

/// A set-aside area lost between runs takes what it held with it: the next run says how many recorded entries went,
/// once.
#[cfg(unix)]
#[test]
fn a_lost_set_aside_area_is_reported_with_the_entries_its_record_named() {
    use loom_vcs_core::wc::disk::DiskBackend;
    let mut store = Store::<crate::on_disk::Directory>::with(&[("a.txt", "1"), ("b.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2"), ("b.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let place = store.lane(copy).place;
    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    let set = set_aside(&place).len() as u64;
    assert!(set > 0, "the run set files aside");

    std::fs::remove_dir_all(DiskBackend::freeing_path(&place).unwrap()).unwrap();
    let settings = store.backend.settings_mut().clone();
    store.backend = DiskBackend::new(settings);
    let report = run(&mut store, copy, false);
    assert_eq!(report.set_aside.lost, set, "{report:?}");
    assert_eq!(run(&mut store, copy, false).set_aside.lost, 0, "reported once");
}

#[cfg(unix)]
fn walkdir_count(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|entry| 1 + if entry.file_type().unwrap().is_dir() { walkdir_count(&entry.path()) } else { 0 })
        .sum()
}

/// A generation that leaves its slot between the look and the move is looked for again by the next run.
#[test]
fn a_generation_that_leaves_its_slot_during_the_run_is_kept_for_the_next_run() {
    let (mut store, copy, old) = retired_one::<Outside>();
    let place = store.lane(copy).place;
    store.outside.during(During::Move, Act::MoveAway { place, generation: old });
    assert_eq!(one(&mut store, copy).disposition, Disposition::Kept(Kept::Moved));
    assert!(matches!(one(&mut store, copy).disposition, Disposition::Missing { .. }));
}

fn an_entry_of_the_prune_area_no_record_names_is_reported_by_every_run_and_never_touched<D: Disk>() {
    let (mut store, copy, _) = retired_one::<D>();
    let place = store.lane(copy).place;
    store.outside.plant_prune(&place, &[("theirs.txt", b"theirs")]).unwrap();
    let first = run(&mut store, copy, false);
    assert_eq!(first.found.len(), 1, "{first:?}");
    let second = run(&mut store, copy, false);
    assert_eq!(second.found, first.found);
    let theirs = &first.found[0];
    assert_eq!((theirs.at, &theirs.backup), (AreaEntry::Prune, &None));
    assert_eq!(store.read_generation(&theirs.binding, "theirs.txt").as_deref(), Some("theirs"));
    let trees = store.history.trees();
    let backed_up = store.history.backups().iter().any(|t| trees.file(t, "theirs.txt").unwrap().is_some());
    assert!(!backed_up, "only reported: a person decides what it is");
}

/// The root is removed only while it is empty: a file put in it after the walk keeps it, and the next run saves the
/// file and frees the generation.
#[test]
fn a_file_put_in_the_root_after_the_walk_keeps_it_for_the_next_run() {
    let (mut store, copy, old) = retired_one::<Outside>();
    store.outside.write_during(During::RemoveRoot, &old, "last.txt", Some(b"last"));
    let report = one(&mut store, copy);
    assert_eq!(left_paths(&report.disposition), [(String::new(), Left::NotEmpty)]);
    assert_eq!(store.retired(copy)[0].prune, PruneState::RootRemoving);

    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    assert_eq!(store.change_file("last.txt").as_deref(), Some("last"));
}

fn ignored_files_are_backed_up_and_caches_are_not_read<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1"), ("build/keep.txt", "tracked")]);
    store.cache("build/");
    store.ignore("notes/");
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2"), ("build/keep.txt", "tracked")]);
    store.lanes().update(copy).unwrap();
    store.outside.write(&old, "build/keep.txt", Some(b"late")).unwrap();
    store.outside.write(&old, "build/out.o", Some(b"object")).unwrap();
    store.outside.write(&old, "notes/late.txt", Some(b"mine")).unwrap();

    let report = one(&mut store, copy);
    assert_eq!(report.disposition, Disposition::Freed);
    assert_eq!(store.change_file("build/keep.txt").as_deref(), Some("late"), "a tracked file is never a cache's");
    assert_eq!(store.change_file("notes/late.txt"), None, "ignored files never enter the change");
    let trees = store.history.trees();
    let in_backup =
        |path| report.backups.iter().any(|b| b.why == Why::Ignored && trees.file(&b.tree, path).unwrap().is_some());
    assert!(in_backup("notes/late.txt"), "the ignored file is backed up before its generation is removed");
    assert!(!in_backup("build/out.o"), "caches are rebuilt by their tools, not saved");
}

/// Once removal began, the next run still backs up an ignored file written since, before it removes it: a file joins
/// what may be removed only when this run saved its bytes somewhere.
fn an_ignored_file_written_after_removal_began_is_backed_up_before_it_is_removed<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    store.ignore("notes/");
    store.outside.make_unreadable(&old, "late.txt").unwrap();
    assert!(matches!(one(&mut store, copy).disposition, Disposition::Partial { .. }));
    store.outside.write(&old, "notes/secret.txt", Some(b"mine")).unwrap();

    let report = one(&mut store, copy);
    let trees = store.history.trees();
    let backed_up = report
        .backups
        .iter()
        .any(|b| b.why == Why::Ignored && trees.file(&b.tree, "notes/secret.txt").unwrap().is_some());
    assert!(backed_up, "the ignored file is in a backup before it is removed: {report:?}");
    assert_eq!(store.change_file("notes/secret.txt"), None, "ignored files never enter the change");
}

/// A cache is listed, never read: a cache file written during the read is not judged as a torn read, and the walk
/// leaves it because its ctime moved since the listing.
#[test]
fn a_cache_file_written_during_the_read_is_left_as_changed_after_capture() {
    let (mut store, copy, old) = retired_one::<Outside>();
    store.backend.cache("build/");
    store.outside.write(&old, "build/out.o", Some(b"object")).unwrap();
    store.outside.write_during(During::Read, &old, "build/out.o", Some(b"newer"));

    let report = one(&mut store, copy);
    assert_eq!(left_paths(&report.disposition), vec![("build/out.o".to_string(), Left::ChangedAfterCapture)]);
}

/// A file carried into a generation at its build was never written there, so no write stamped it. The read that
/// admits it also puts it in the backup, so its generation is freed with its bytes kept.
fn a_carried_ignored_file_is_backed_up_before_its_generation_is_freed<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    store.ignore("notes/");
    let copy = store.create("main");
    let first = store.lane(copy).live.unwrap().binding;
    store.write(copy, "notes/n.txt", "mine");
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    let carried = store.lane(copy).live.unwrap();
    store.move_change(&[("a.txt", "3")]);
    store.lanes().update(copy).unwrap();
    store.outside.write(&first, "notes/n.txt", Some(b"changed")).unwrap();
    store.write(copy, "notes/n.txt", "edited");

    let report = run(&mut store, copy, false);
    let of_carried = report.generations.iter().find(|g| g.generation == carried.id).expect("the carried generation");
    assert_eq!(of_carried.disposition, Disposition::Freed, "{report:?}");
    let trees = store.history.trees();
    let kept = of_carried.backups.iter().any(|b| {
        b.why == Why::Ignored && trees.file(&b.tree, "notes/n.txt").unwrap().is_some_and(|f| &*f.bytes == b"mine")
    });
    assert!(kept, "the carried bytes are in its backup: {report:?}");
}

/// A sound read is not enough to remove a file: the walk leaves every file whose bytes what the commit saved does not
/// hold, as when the backup misses an ignored file the read admitted, or the saved tree misses the file or holds other
/// bytes at its path.
fn a_file_the_committed_trees_do_not_hold_is_left_in_place<D: Disk>() {
    type Tamper<D> = fn(&mut Store<D>, &TreeId, PruneCapture) -> PruneCapture;
    let no_backup: Tamper<D> = |_, _, honest| PruneCapture { ignored: None, ..honest };
    let missing: Tamper<D> = |_, since, honest| PruneCapture { tree: since.clone(), ..honest };
    let other_bytes: Tamper<D> = |store, _, honest| {
        let edit = [("late.txt".to_string(), Some(File::normal(&b"other"[..])))];
        PruneCapture { tree: store.history.trees_mut().edit(&honest.tree, &edit).unwrap(), ..honest }
    };
    for (tamper, path) in [(no_backup, "notes/n.txt"), (missing, "late.txt"), (other_bytes, "late.txt")] {
        let (mut store, copy, old) = retired_one::<D>();
        store.ignore("notes/");
        store.outside.write(&old, "notes/n.txt", Some(b"mine")).unwrap();
        let retired = store.retired(copy).remove(0);
        let since = &retired.last_capture;
        let place = store.lane(copy).place;
        let Moved::Moved { root, .. } = store.backend.move_to_prune(&place, &retired).unwrap() else { panic!("moved") };
        let trees = store.history.trees_mut();
        let honest = store.backend.capture_for_prune(trees, &root, &retired.generation, since, Capture::Whole).unwrap();
        assert!(honest.set.left.is_empty(), "every read was admitted: {honest:?}");
        let committed = tamper(&mut store, since, honest);

        let trees = store.history.trees();
        let left = store.backend.set_aside_captured(trees, &root, &retired.generation, &committed).unwrap();
        assert_eq!(left, vec![(path.to_string(), Left::NotSaved)], "only {path} is not held");
        let kept = if path == "late.txt" { "late" } else { "mine" };
        assert_eq!(store.read_generation(&old, path).as_deref(), Some(kept), "{path} is still in place");
    }
}

/// A file the change and the retired generation both moved is saved inside the change's conflict, both versions whole,
/// and only then is the generation freed: the walk's "held" rests on the carry keeping both sides of a conflict.
fn a_file_both_sides_moved_is_kept_whole_in_the_conflict_before_its_generation_is_freed<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    store.outside.write(&old, "a.txt", Some(b"mine")).unwrap();

    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    let merged = store.change_file("a.txt");
    assert_eq!(merged.as_deref(), Some("<<<<<<< change\n2=======\nmine>>>>>>> copy\n"), "both versions are whole");
}

/// Lane operations take the copy lock as usual while a prune holds its own lock for its long reads and removals.
fn a_lane_operation_runs_while_a_prune_holds_its_lock<D: Disk>() {
    let (mut store, copy, _) = retired_one::<D>();
    let place = store.lane(copy).place;
    let held = store.backend.lock_prune(&place).unwrap();
    store.move_change(&[("a.txt", "3"), ("b.txt", "b")]);
    assert!(store.lanes().update(copy).unwrap().published);
    assert!(
        prune(&mut store.history, &mut store.backend, copy, PruneOptions::default()).is_err(),
        "one prune at a time"
    );
    drop(held);
}

/// What a person sees before deciding to prune: each generation's state, where it is and what it holds, as a prune
/// moves it along.
#[test]
fn costs_follow_each_generation_through_a_prune() {
    let (mut store, copy, old) = retired_one::<Outside>();
    let cost = |store: &mut Store| costs(&store.history, &mut store.backend, copy).unwrap();
    let [before] = &cost(&mut store)[..] else { panic!("one retired generation") };
    assert_eq!((before.state, before.location), (PruneState::Retired, Location::Slot));
    assert!(before.at.starts_with("slots/"), "{}", before.at);
    assert_eq!(before.size.map(|size| size.bytes.n), Some(4));

    store.outside.write_during(During::Read, &old, "late.txt", Some(b"later"));
    one(&mut store, copy);
    let [during] = &cost(&mut store)[..] else { panic!("one retired generation") };
    assert_eq!((during.state, during.location), (PruneState::Removing, Location::Prune { empty: false }));
    assert_eq!(during.size.map(|size| size.bytes.n), Some(5), "only the file left for the next run");

    let place = store.lane(copy).place;
    assert!(store.outside.move_away(&place, &old).unwrap());
    let [gone] = &cost(&mut store)[..] else { panic!("one retired generation") };
    assert_eq!((gone.location, gone.at.as_str(), gone.size), (Location::Nowhere, "", None));

    assert_eq!(one(&mut store, copy).disposition, Disposition::Missing { state: PruneState::Removing });
    assert!(cost(&mut store).is_empty());
}

fn close_archives_then_frees_every_generation_and_frees_the_name<D: Disk>() {
    let (mut store, copy, _) = retired_one::<D>();
    store.write(copy, "mine.txt", "edit");
    assert_eq!(close_target(&store.history, "main").unwrap(), CloseTarget::Copy(copy));

    let report = close(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
    assert_eq!(report.archive, Some(ArchiveOutcome::Archived));
    assert_eq!(report.generations.len(), 2, "the generation retired before, and the one the archive retired");
    assert!(report.generations.iter().all(|g| g.disposition == Disposition::Freed), "{report:?}");
    assert_eq!(store.change_file("mine.txt").as_deref(), Some("edit"));
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
    assert!(store.retired(copy).is_empty());

    let again = store.create("main");
    assert_ne!(again, copy, "the name is free for a new copy");
}

/// An archive moves the copy into a fresh slot no build ever named, so the build log knows nothing of it there. A prune
/// finds the generation by the lane's record, carries what was written into it since, and frees it.
#[test]
fn an_archived_generation_in_a_slot_no_build_named_is_saved_and_freed() {
    let mut store = Store::<Outside>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let place = store.lane(copy).place;
    let live = store.lane(copy).live.unwrap();
    store.lanes().archive(copy).unwrap();
    let retired = store.retired(copy);
    let [archived] = &retired[..] else { panic!("the archived generation retires: {retired:?}") };
    let built = store.outside.area_view(&place).unwrap().built;
    assert!(!built.contains_key(&archived.slot), "no build named slot {}", archived.slot);
    store.outside.write(&live.binding, "late.txt", Some(b"late")).unwrap();

    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
    assert!(store.retired(copy).is_empty());
}

/// A close whose archive stops before it is recorded says so, and prunes nothing.
fn close_prunes_nothing_until_the_archive_is_durable<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    let place = store.lane(copy).place;
    store.outside.take_name(&place, &[("theirs.txt", b"theirs")]).unwrap();

    let report = close(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
    assert_eq!(report.archive, Some(ArchiveOutcome::NotArchived(Obstruction::ForeignAtName)));
    assert_eq!(store.lane(copy).pending, None, "no archive was recorded");
    assert!(report.generations.is_empty());
    assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("late"));
    assert_eq!(store.retired(copy).len(), 1);
}

/// A close whose archive is recorded but cannot finish, because another process took the slot it names, reports the
/// archive as pending and prunes nothing.
#[test]
fn close_reports_a_recorded_archive_that_cannot_finish_as_pending() {
    let (mut store, copy, _) = retired_one::<Outside>();
    let place = store.lane(copy).place;
    run_to(&mut store.lanes().start(copy, Op::Archive).unwrap(), Step::Act);
    let slot = store.lane(copy).pending.expect("the archive is recorded").slot;
    store.outside.plant_slot(&place, slot, &[("theirs.txt", b"theirs")]).unwrap();

    let report = close(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
    assert_eq!(report.archive, Some(ArchiveOutcome::Pending(Obstruction::ForeignInSlot)));
    assert!(report.generations.is_empty());
    assert_eq!(store.retired(copy).len(), 1);
}

/// A close cut between its archive and its prune, after which a new copy takes the name: a retry by name could mean
/// either copy, so it does nothing and names both; a retry by id finishes the old copy, after which the name means the
/// new copy again.
fn a_close_retried_by_name_after_the_name_was_reused_names_both_copies_and_frees_nothing<D: Disk>() {
    let (mut store, old_copy, old) = retired_one::<D>();
    store.lanes().archive(old_copy).unwrap();
    let new_copy = store.create("main");

    let target = close_target(&store.history, "MAIN").unwrap();
    assert_eq!(target, CloseTarget::Unclear { copies: vec![new_copy, old_copy] });
    assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("late"), "nothing freed");
    assert!(store.lane(new_copy).live.is_some(), "the new copy is untouched");

    let report = close(&mut store.history, &mut store.backend, old_copy, PruneOptions::default()).unwrap();
    assert_eq!(report.archive, Some(ArchiveOutcome::Archived));
    assert!(report.generations.iter().all(|g| g.disposition == Disposition::Freed), "{report:?}");
    assert_eq!(close_target(&store.history, "main").unwrap(), CloseTarget::Copy(new_copy));
}

/// A name no copy holds still means the archived copy that had it: a close cut short is finished by name, and a close
/// of a copy already closed does nothing.
fn a_name_no_copy_holds_means_the_archived_copy_that_had_it<D: Disk>() {
    let (mut store, copy, _) = retired_one::<D>();
    store.lanes().archive(copy).unwrap();
    assert_eq!(close_target(&store.history, "main").unwrap(), CloseTarget::Copy(copy));
    close(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();

    assert_eq!(close_target(&store.history, "main").unwrap(), CloseTarget::Copy(copy));
    let report = close(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
    assert_eq!((report.archive, report.generations.len()), (Some(ArchiveOutcome::Archived), 0));

    let err = close_target(&store.history, "never").unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err}");
}

/// Two copies that had a name, both closed: the name could mean either, so it resolves to neither.
fn a_name_two_closed_copies_had_resolves_to_neither<D: Disk>() {
    let (mut store, first, _) = retired_one::<D>();
    close(&mut store.history, &mut store.backend, first, PruneOptions::default()).unwrap();
    let second = store.create("main");
    close(&mut store.history, &mut store.backend, second, PruneOptions::default()).unwrap();

    let target = close_target(&store.history, "main").unwrap();
    assert_eq!(target, CloseTarget::Unclear { copies: vec![first, second] });
}

/// A build a killed update left behind is never removed by a sweep: it is recorded as abandoned, and a prune saves
/// what was written into it to a backup, never into the change, before freeing it.
fn an_abandoned_build_is_backed_up_then_freed_and_never_reaches_the_change<D: Disk>() {
    let mut store = Store::<D>::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    store.move_change(&[("a.txt", "2")]);
    let mut lanes = store.lanes();
    let mut killed = lanes.start(copy, Op::Update).unwrap();
    run_to(&mut killed, Step::WritePending);
    drop(killed);
    let place = store.lane(copy).place;
    let build = store.backend.area(&place).unwrap().into_iter().find_map(|item| match item.entry {
        AreaEntry::Slot { generation, .. } => Some((generation, item.binding)),
        _ => None,
    });
    let (number, binding) = build.expect("the build is in its slot");
    store.outside.write(&binding, "stray.txt", Some(b"stray")).unwrap();

    store.move_change(&[("a.txt", "3")]);
    let update = store.lanes().update(copy).unwrap();
    let never_published = update.backups.iter().filter(|b| b.why == Why::NeverPublished);
    let trees = store.history.trees();
    let saved = never_published.filter(|b| trees.file(&b.tree, "stray.txt").unwrap().is_some()).count();
    assert_eq!(saved, 1, "the update that recorded it saved its write: {update:?}");
    let abandoned = store.retired(copy).into_iter().find(|r| r.generation.id == number).expect("recorded");
    assert_eq!((abandoned.change, abandoned.slot), (None, number));

    let report = run(&mut store, copy, false);
    let freed = report.generations.iter().find(|g| g.generation == number).expect("pruned");
    assert_eq!(freed.disposition, Disposition::Freed);
    let trees = store.history.trees();
    let backed_up = store.history.backups().iter().any(|t| trees.file(t, "stray.txt").unwrap().is_some());
    assert!(backed_up, "saved to a backup, by the update that saw the write or by the prune");
    assert_eq!(store.change_file("stray.txt"), None, "never into the change");
    assert_eq!(store.change_file("a.txt").as_deref(), Some("3"));
    store.assert_no_leak(copy);
}

/// Starts a prune of `copy` and runs it until its next step is `step`.
fn prune_to<D: Disk>(store: &mut Store<D>, copy: CopyId, step: PruneStep) -> PausedPrune {
    let mut pruning = Pruning::start(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
    while pruning.at().map(|(_, at)| at) != Some(step) {
        assert!(pruning.step().unwrap(), "the run ended before {step:?}");
    }
    pruning.pause()
}

fn resume<D: Disk>(store: &mut Store<D>, paused: PausedPrune) -> Pruning<'_> {
    Pruning::resume(&mut store.history, &mut store.backend, paused)
}

/// Publishes the lanes as `edit` leaves them, with nothing carried: a store written by hand.
fn publish_lanes<D: Disk>(store: &mut Store<D>, edit: impl FnOnce(&mut LaneRoot, &mut dyn NodeStore)) {
    let head = store.history.head().unwrap();
    let mut lanes = head.lanes;
    edit(&mut lanes, store.history.nodes_mut());
    let published = store.history.publish(&head, Edit { lanes, carries: vec![], backups: vec![] }).unwrap();
    assert!(matches!(published, Published::Done(_)));
}

/// What a finished prune of the one generation `retired_one` leaves: freed, with what was written saved.
fn assert_freed_and_saved<D: Disk>(store: &mut Store<D>, copy: CopyId) {
    let report = one(store, copy);
    assert_eq!(report.disposition, Disposition::Freed, "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
    assert!(store.retired(copy).is_empty());
    store.assert_no_leak(copy);
}

fn a_prune_dropped_between_any_two_steps_is_finished_by_the_next_run<D: Disk>() {
    let mut seen = vec![];
    for steps in 0.. {
        let (mut store, copy, _) = retired_one::<D>();
        let mut pruning =
            Pruning::start(&mut store.history, &mut store.backend, copy, PruneOptions::default()).unwrap();
        for _ in 0..steps {
            pruning.step().unwrap();
        }
        let Some((_, at)) = pruning.at() else { break };
        drop(pruning);
        seen.push(at);
        if at == PruneStep::Clear {
            // The root is gone while its removal is recorded: no run can tell its own removal from a move by another
            // process, so the generation is reported missing, never freed.
            let report = one(&mut store, copy);
            assert_eq!(report.disposition, Disposition::Missing { state: PruneState::RootRemoving });
            assert!(store.retired(copy).is_empty());
        } else {
            assert_freed_and_saved(&mut store, copy);
        }
    }
    use PruneStep::*;
    assert_eq!(seen, [Look, Move, Fence, Capture, Commit, Remove, RemoveRoot, Clear]);
}

/// Only a prune moves a generation through its prune states: an update, an archive and a create that takes the name
/// again each leave a generation part way through its prune as they found it, for the next prune to finish.
fn no_operation_moves_a_generation_through_its_prune<D: Disk>() {
    for (stop, state) in [(PruneStep::Remove, PruneState::Removing), (PruneStep::Clear, PruneState::RootRemoving)] {
        let (mut store, copy, _) = retired_one::<D>();
        drop(prune_to(&mut store, copy, stop));
        let before = store.retired(copy);
        assert_eq!(before.iter().map(|r| r.prune).collect::<Vec<_>>(), [state], "stopped at {stop:?}");
        let unchanged = |store: &Store<D>, op: &str| {
            let after = store.retired(copy);
            let kept: Vec<&Retired> =
                after.iter().filter(|r| before.iter().any(|b| b.generation == r.generation)).collect();
            assert_eq!(kept, before.iter().collect::<Vec<_>>(), "{op} after a prune stopped at {stop:?}");
        };

        store.move_change(&[("a.txt", "3")]);
        assert!(store.lanes().update(copy).unwrap().published);
        unchanged(&store, "update");
        store.lanes().archive(copy).unwrap();
        unchanged(&store, "archive");
        store.create("main");
        unchanged(&store, "create");

        let report = run(&mut store, copy, false);
        let (stopped, rest) = report.generations.split_first().expect("the stopped generation");
        let finished =
            if state == PruneState::RootRemoving { Disposition::Missing { state } } else { Disposition::Freed };
        assert_eq!(stopped.disposition, finished, "{report:?}");
        assert!(rest.iter().all(|g| g.disposition == Disposition::Freed), "{report:?}");
        assert!(store.retired(copy).is_empty());
    }
}

#[test]
fn a_prune_stopped_inside_any_step_is_finished_by_the_next_run() {
    for during in [During::Locate, During::Move, During::Fence, During::Read, During::Walk, During::RemoveRoot] {
        let (mut store, copy, _) = retired_one::<Outside>();
        store.outside.during(during, Act::Stop);
        let stopped = prune(&mut store.history, &mut store.backend, copy, PruneOptions::default());
        assert!(stopped.is_err(), "stopped during {during:?}");
        assert_freed_and_saved(&mut store, copy);
    }
}

/// A lane operation may capture a retired generation while a prune reads it: the prune's read is older, and carrying
/// it onto the change would undo that capture.
fn a_capture_made_during_the_read_is_kept_and_the_next_run_frees_the_generation<D: Disk>() {
    let (mut store, copy, old) = retired_one::<D>();
    let paused = prune_to(&mut store, copy, PruneStep::Commit);
    store.outside.hold(&old, HeldBy::CurrentDirectory).unwrap();
    store.outside.write(&old, "late.txt", Some(b"later")).unwrap();
    store.lanes().update(copy).unwrap();
    assert_eq!(store.change_file("late.txt").as_deref(), Some("later"));
    store.outside.release(&old).unwrap();

    let report = resume(&mut store, paused).finish().unwrap();
    assert_eq!(report.generations.len(), 1, "{report:?}");
    assert_eq!(report.generations[0].disposition, Disposition::Kept(Kept::CapturedMeanwhile));
    assert_eq!(store.change_file("late.txt").as_deref(), Some("later"), "the newer capture stands");
    assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("later"), "nothing removed");

    let report = run(&mut store, copy, false);
    assert!(report.generations.iter().all(|g| g.disposition == Disposition::Freed), "{report:?}");
    assert_eq!(store.change_file("late.txt").as_deref(), Some("later"));
    assert!(store.retired(copy).is_empty());
}

fn a_generation_a_pending_publish_names_is_left_to_that_publish<D: Disk>() {
    let by_id = |retired: &Retired| Pending {
        kind: PendingKind::Update,
        slot: GenId(retired.slot.0 + 1000),
        next: None,
        prior: Some(retired.generation.clone()),
    };
    let by_slot =
        |retired: &Retired| Pending { kind: PendingKind::Archive, slot: retired.slot, next: None, prior: None };
    for names in [by_id, by_slot] {
        let (mut store, copy, _) = retired_one::<D>();
        let retired = store.retired(copy).remove(0);
        let mut lane = store.lane(copy);
        lane.pending = Some(names(&retired));
        publish_lanes(&mut store, |lanes, nodes| lanes.put_lane(nodes, &lane).unwrap());

        let report = one(&mut store, copy);
        assert_eq!(report.disposition, Disposition::Kept(Kept::Pending));
        assert_eq!(store.retired(copy), [retired], "untouched");
        assert_eq!(store.change_file("late.txt"), None, "not read");
    }
}

/// Only a prune removes a retired record, and the prune lock keeps every other prune out: a record gone under it was
/// removed by something that is not loom, and the run stops rather than report the generation freed.
fn a_record_that_vanishes_under_the_prune_lock_is_refused<D: Disk>() {
    let (mut store, copy, _) = retired_one::<D>();
    let paused = prune_to(&mut store, copy, PruneStep::Commit);
    let generation = store.retired(copy)[0].generation.id;
    publish_lanes(&mut store, |lanes, nodes| lanes.remove_retired(nodes, copy, generation).unwrap());
    let err = resume(&mut store, paused).finish().unwrap_err();
    assert!(matches!(&err, Error::Refused(why) if why.contains("vanished")), "{err}");
}

/// The walk checks a file's ctime, then sets it aside. A write that lands between the two goes with that file into the
/// freeing area, where freeing backs it up before it frees the file; every other file written at that moment changes
/// its ctime, is left, and the next run saves the new bytes.
#[cfg(all(unix, feature = "test-fault"))]
#[test]
fn a_write_between_the_check_and_the_set_aside_is_never_lost() {
    use loom_vcs_core::wc::disk::points;

    let (mut store, copy, old) = retired_one::<crate::on_disk::Directory>();
    let place = store.lane(copy).place;
    let written = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let act = {
        let (outside, old, written) = (store.outside.clone(), old.clone(), written.clone());
        move |_: &str| {
            let mut written = written.borrow_mut();
            if written.is_empty() {
                let at = outside.generation(&old);
                for entry in std::fs::read_dir(&at).unwrap() {
                    let name = entry.unwrap().file_name().into_string().unwrap();
                    std::fs::write(at.join(&name), "gap").unwrap();
                    written.push(name);
                }
            }
        }
    };
    let report = points::acting_at(points::PRUNE_SET_ASIDE, act, || run(&mut store, copy, false)).generations.remove(0);
    let written = written.borrow().clone();
    assert!(!written.is_empty(), "the walk reached a set-aside");
    let at = store.outside.generation(&old);

    let moved: Vec<String> = written.iter().filter(|name| !at.join(name).exists()).cloned().collect();
    assert_eq!(moved.len(), 1, "only the file being set aside left the generation: {moved:?}");
    let mut left = left_paths(&report.disposition);
    left.sort_by(|a, b| a.0.cmp(&b.0));
    let mut kept: Vec<String> = written.iter().filter(|name| at.join(name).exists()).cloned().collect();
    kept.sort();
    let named: Vec<(String, Left)> = kept.iter().map(|name| (name.clone(), Left::ChangedAfterCapture)).collect();
    assert_eq!(left, named, "every other file written in the gap is left and named");

    assert_eq!(one(&mut store, copy).disposition, Disposition::Freed);
    for name in kept {
        let saved = store.change_file(&name);
        assert!(saved.as_deref().is_some_and(|text| text.contains("gap")), "the next run saved {name}: {saved:?}");
    }
    run(&mut store, copy, false);
    assert!(saved_or_kept(&store, &place, &moved[0], b"gap"), "the write in the gap was lost");
}

on_both_backends!(
    a_generation_is_saved_then_freed_and_its_size_reported,
    a_deletion_made_before_the_prune_is_recorded,
    a_generation_a_process_uses_is_skipped_unless_held_is_given,
    a_generation_a_process_starts_using_before_the_walk_is_kept_whole,
    an_unreadable_file_is_left_and_named_and_the_rest_is_freed,
    a_generation_moved_away_is_reported_missing_and_its_record_removed,
    a_generation_moved_out_during_the_run_is_kept_and_never_reported_freed,
    a_generation_pruned_as_missing_that_comes_back_is_foreign,
    a_later_look_in_the_same_process_sees_no_holder_of_a_root_an_earlier_run_kept,
    an_entry_of_the_prune_area_no_record_names_is_reported_by_every_run_and_never_touched,
    ignored_files_are_backed_up_and_caches_are_not_read,
    a_lane_operation_runs_while_a_prune_holds_its_lock,
    close_archives_then_frees_every_generation_and_frees_the_name,
    close_prunes_nothing_until_the_archive_is_durable,
    a_close_retried_by_name_after_the_name_was_reused_names_both_copies_and_frees_nothing,
    a_name_no_copy_holds_means_the_archived_copy_that_had_it,
    an_abandoned_build_is_backed_up_then_freed_and_never_reaches_the_change,
    a_carried_file_that_cannot_be_read_is_left,
    a_carried_ignored_file_is_backed_up_before_its_generation_is_freed,
    a_file_both_sides_moved_is_kept_whole_in_the_conflict_before_its_generation_is_freed,
    a_file_the_committed_trees_do_not_hold_is_left_in_place,
    an_ignored_file_written_after_removal_began_is_backed_up_before_it_is_removed,
    a_name_two_closed_copies_had_resolves_to_neither,
    a_prune_dropped_between_any_two_steps_is_finished_by_the_next_run,
    no_operation_moves_a_generation_through_its_prune,
    a_capture_made_during_the_read_is_kept_and_the_next_run_frees_the_generation,
    a_generation_a_pending_publish_names_is_left_to_that_publish,
    a_record_that_vanishes_under_the_prune_lock_is_refused,
);
