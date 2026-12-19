//! Reclaiming retired generations: never while a process can reach one, and never before its last bytes are saved.

use loom_vcs_core::lanes::backend::{CopyBackend, HeldBy};
use loom_vcs_core::lanes::decide::reclaim::Here;
use loom_vcs_core::lanes::engine::{Reclaimed, reclaim};
use loom_vcs_core::lanes::history::History;
use loom_vcs_core::lanes::ids::{BootId, CopyId};
use loom_vcs_core::lanes::lane::Binding;
use loom_vcs_core::lanes::memory::During;

use super::fixture::Store;

/// A store whose copy has one retired generation; returns the copy and that generation.
fn retired_one() -> (Store, CopyId, Binding) {
    let mut store = Store::with(&[("a.txt", "1")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2")]);
    store.lanes().update(copy).unwrap();
    (store, copy, old)
}

fn reclaim_all(store: &mut Store, copy: CopyId) -> Vec<Reclaimed> {
    let outcomes = reclaim(&mut store.history, &mut store.backend, copy).unwrap();
    outcomes.into_iter().map(|o| o.reclaimed).collect()
}

#[test]
fn a_generation_no_process_holds_is_freed() {
    let (mut store, copy, _) = retired_one();
    assert_eq!(reclaim_all(&mut store, copy), [Reclaimed::Freed]);
    assert!(store.retired(copy).is_empty());
    store.assert_no_leak(copy);
}

#[test]
fn a_held_generation_is_kept_until_a_reboot_ends_its_holder() {
    let (mut store, copy, old) = retired_one();
    store.outside.hold(&old, HeldBy::CurrentDirectory).unwrap();
    assert!(matches!(reclaim_all(&mut store, copy)[..], [Reclaimed::Kept(_)]));
    assert_eq!(store.read_generation(&old, "a.txt").as_deref(), Some("1"), "the holder still reads its files");

    store.outside.reboot(BootId([2; 16]));
    assert_eq!(reclaim_all(&mut store, copy), [Reclaimed::Freed]);
}

#[test]
fn a_generation_a_mount_exposes_is_kept_across_reboots_and_put_back_in_its_slot() {
    let (mut store, copy, old) = retired_one();
    store.outside.hold(&old, HeldBy::Mount).unwrap();
    store.outside.reboot(BootId([2; 16]));
    assert!(matches!(reclaim_all(&mut store, copy)[..], [Reclaimed::Kept(_)]));
    assert!(matches!(reclaim_all(&mut store, copy)[..], [Reclaimed::Kept(_)]), "a second attempt starts from its slot");
    assert_eq!(store.read_generation(&old, "a.txt").as_deref(), Some("1"));
}

#[test]
fn bytes_written_into_a_retired_generation_reach_the_change_before_it_is_unlinked() {
    let mut store = Store::with(&[("a.txt", "1"), ("b.txt", "b")]);
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2"), ("b.txt", "b")]);
    store.lanes().update(copy).unwrap();
    store.outside.write(&old, "late.txt", Some(b"late")).unwrap();
    store.outside.write(&old, "b.txt", None).unwrap();

    assert_eq!(reclaim_all(&mut store, copy), [Reclaimed::Freed]);
    assert_eq!(store.change_file("late.txt").as_deref(), Some("late"));
    assert_eq!(store.change_file("a.txt").as_deref(), Some("2"));
    assert_eq!(
        store.change_file("b.txt"),
        None,
        "loom removes nothing from an unmarked generation: a deletion is real"
    );
}

#[test]
fn declared_caches_are_freed_and_tracked_files_kept_while_a_generation_waits() {
    let mut store = Store::with(&[("a.txt", "1"), ("build/keep.txt", "tracked")]);
    store.backend.cache("build/");
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.write(copy, "build/out.o", "object");
    store.move_change(&[("a.txt", "2"), ("build/keep.txt", "tracked")]);
    store.lanes().update(copy).unwrap();
    store.outside.hold(&old, HeldBy::Mount).unwrap();

    assert!(matches!(reclaim_all(&mut store, copy)[..], [Reclaimed::Kept(_)]));
    assert_eq!(store.read_generation(&old, "build/out.o"), None, "the cache was freed");
    assert_eq!(store.read_generation(&old, "build/keep.txt").as_deref(), Some("tracked"));
}

#[test]
fn an_entry_at_the_reclaim_path_is_kept_and_backed_up_and_the_generation_stays_in_its_slot() {
    let (mut store, copy, old) = retired_one();
    let place = store.lane(copy).place;
    let retired = store.retired(copy).remove(0);
    store.outside.plant_reclaim(&place, retired.generation.id, &[("theirs.txt", b"theirs")]).unwrap();

    let outcomes = reclaim(&mut store.history, &mut store.backend, copy).unwrap();
    assert!(matches!(outcomes[0].reclaimed, Reclaimed::Kept(_)), "{outcomes:?}");
    assert_eq!(store.retired(copy), std::slice::from_ref(&retired), "the generation is still retired, in its slot");
    assert_eq!(store.backend.find_retired(&place, &retired).unwrap(), (Here::It, Here::Foreign));
    assert_eq!(store.read_generation(&old, "a.txt").as_deref(), Some("1"));
    let trees = store.history.trees();
    let backed_up = store.history.backups().iter().any(|t| trees.file(t, "theirs.txt").unwrap().is_some());
    assert!(backed_up, "the entry at the reclaim path is captured into a backup");
}

#[test]
fn a_late_write_to_a_tracked_file_under_a_cache_and_an_ignored_file_are_saved_before_the_unlink() {
    let mut store = Store::with(&[("a.txt", "1"), ("build/keep.txt", "tracked")]);
    store.backend.cache("build/");
    store.backend.ignore("notes/");
    let copy = store.create("main");
    let old = store.lane(copy).live.unwrap().binding;
    store.move_change(&[("a.txt", "2"), ("build/keep.txt", "tracked")]);
    store.lanes().update(copy).unwrap();
    store.outside.write(&old, "build/keep.txt", Some(b"late")).unwrap();
    store.outside.write(&old, "notes/late.txt", Some(b"mine")).unwrap();

    assert_eq!(reclaim_all(&mut store, copy), [Reclaimed::Freed]);
    assert_eq!(store.change_file("build/keep.txt").as_deref(), Some("late"), "a tracked file is never a cache's");
    assert_eq!(store.change_file("notes/late.txt"), None, "ignored files never enter the change");
    let trees = store.history.trees();
    let archived = store.history.backups().iter().any(|t| trees.file(t, "notes/late.txt").unwrap().is_some());
    assert!(archived, "the ignored file is archived before its generation is unlinked");
}

/// A writer that still reaches a retired generation may write after its final capture: during the proof, or after
/// the mark while it is unlinked. Either write breaks the exclusion the reclaim holds, so the generation is kept and
/// the next reclaim saves the write before freeing it.
#[test]
fn a_write_after_the_final_capture_is_never_unlinked_unsaved() {
    for during in [During::Prove, During::Unlink] {
        let (mut store, copy, old) = retired_one();
        store.outside.write_during(during, &old, "late.txt", Some(b"late"));
        assert!(matches!(reclaim_all(&mut store, copy)[..], [Reclaimed::Kept(_)]), "{during:?}");
        assert_eq!(store.read_generation(&old, "late.txt").as_deref(), Some("late"), "{during:?}");

        assert_eq!(reclaim_all(&mut store, copy), [Reclaimed::Freed], "{during:?}");
        assert_eq!(store.change_file("late.txt").as_deref(), Some("late"), "{during:?}");
        store.assert_no_leak(copy);
    }
}
