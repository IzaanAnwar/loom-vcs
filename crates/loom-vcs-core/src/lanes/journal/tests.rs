use std::collections::BTreeSet;

use super::*;

fn paths(generation: u64, names: &[&str]) -> Dirty {
    Dirty::Paths(names.iter().map(|path| Touched { generation: GenId(generation), path: path.to_string() }).collect())
}

fn file_len(dir: &Path) -> u64 {
    std::fs::metadata(dir.join(JOURNAL)).map_or(0, |meta| meta.len())
}

/// A save clears only what it read; an append between its read and its clear stays for the next save.
#[test]
fn an_append_after_a_save_read_the_journal_stays_open_after_its_clear() {
    let dir = tempfile::tempdir().unwrap();
    let mut hook = FileJournal::make(dir.path()).unwrap();
    let mut save = FileJournal::at(dir.path());
    hook.append(&paths(1, &["a.txt"])).unwrap();
    let read = save.open().unwrap();
    assert_eq!(read.dirty, paths(1, &["a.txt"]));
    hook.append(&paths(1, &["b.txt"])).unwrap();
    save.clear_through(&read.through).unwrap();
    assert_eq!(save.open().unwrap().dirty, paths(1, &["b.txt"]));
}

/// An appender that races clears, which rename a new file in, loses nothing: each appended path is read by
/// some save before its clear, or is still open at the end.
#[test]
fn appends_racing_clears_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    FileJournal::make(dir.path()).unwrap();
    let names: Vec<String> = (0..200).map(|n| format!("f{n}.txt")).collect();
    let appender = {
        let (dir, names) = (dir.path().to_path_buf(), names.clone());
        std::thread::spawn(move || {
            let mut hook = FileJournal::at(&dir);
            for name in &names {
                hook.append(&paths(1, &[name])).unwrap();
            }
        })
    };
    let mut save = FileJournal::at(dir.path());
    let mut saved = BTreeSet::new();
    let mut take = |save: &mut FileJournal| {
        let read = save.open().unwrap();
        let Dirty::Paths(read_paths) = read.dirty else { panic!("a journal no one tore read as Unknown") };
        saved.extend(read_paths.into_iter().map(|touched| touched.path));
        save.clear_through(&read.through).unwrap();
    };
    while !appender.is_finished() {
        take(&mut save);
    }
    appender.join().unwrap();
    take(&mut save);
    assert_eq!(saved, names.into_iter().collect::<BTreeSet<_>>());
}

/// A path appended again after a save read it stays open after that save clears: the save captured the path before
/// the second write, so only the second entry tells the next save to read it again.
#[test]
fn a_path_appended_again_after_a_save_read_it_stays_open_after_that_save_clears() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    let read = journal.open().unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    journal.clear_through(&read.through).unwrap();
    assert_eq!(journal.open().unwrap().dirty, paths(1, &["a.txt"]));
}

/// A tear after a save read the journal reads as `Unknown` after that save clears: the entry it cut may name a path
/// the save never read.
#[test]
fn a_tear_after_a_save_read_the_journal_reads_as_unknown_after_its_clear() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    let read = journal.open().unwrap();
    journal.append(&paths(1, &["b.txt"])).unwrap();
    let file = OpenOptions::new().write(true).open(dir.path().join(JOURNAL)).unwrap();
    file.set_len(file_len(dir.path()) - 3).unwrap();
    journal.clear_through(&read.through).unwrap();
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);
}

/// Entry numbers keep growing across clears, so a clear never drops an entry appended after the read it clears for.
#[test]
fn entry_numbers_keep_growing_across_clears() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    let first = journal.open().unwrap().through;
    journal.clear_through(&first).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
    journal.append(&paths(1, &["b.txt"])).unwrap();
    let second = journal.open().unwrap().through;
    assert_eq!(second.journal, first.journal);
    assert!(second.below > first.below);
}

/// An empty set appends nothing; a path already open, and any path under an open `Unknown`, is appended again.
#[test]
fn only_an_empty_set_appends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt", "b.txt"])).unwrap();
    let len = file_len(dir.path());
    journal.append(&Dirty::nothing()).unwrap();
    assert_eq!(file_len(dir.path()), len);
    journal.append(&paths(1, &["b.txt"])).unwrap();
    assert!(file_len(dir.path()) > len);
    journal.append(&Dirty::Unknown).unwrap();
    let len = file_len(dir.path());
    journal.append(&paths(1, &["c.txt"])).unwrap();
    assert!(file_len(dir.path()) > len);
}

/// A torn tail reads as `Unknown`, since the entry it held may be lost; the next append cuts it and puts an
/// `Unknown` in its place, and the clear after a walk empties the journal.
#[test]
fn a_torn_tail_forces_unknown_and_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    journal.append(&paths(1, &["b.txt"])).unwrap();
    let file = OpenOptions::new().write(true).open(dir.path().join(JOURNAL)).unwrap();
    file.set_len(file_len(dir.path()) - 3).unwrap();
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);

    journal.append(&paths(1, &["c.txt"])).unwrap();
    let read = journal.open().unwrap();
    assert_eq!(read.dirty, Dirty::Unknown, "the lost entry is still walked for");
    journal.clear_through(&read.through).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
    journal.append(&paths(1, &["d.txt"])).unwrap();
    assert_eq!(journal.open().unwrap().dirty, paths(1, &["d.txt"]));
}

/// A journal written in another boot reads as `Unknown`, since a plain flush may not have reached the disk
/// before the power went; the clear after the walk starts it again in this boot.
#[test]
fn a_journal_from_another_boot_forces_unknown() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(JOURNAL), header(7, 0, b"before")).unwrap();
    FileJournal::in_boot(dir.path(), b"before").append(&paths(1, &["a.txt"])).unwrap();
    let mut journal = FileJournal::in_boot(dir.path(), b"after");
    let read = journal.open().unwrap();
    assert_eq!(read.dirty, Dirty::Unknown);
    journal.clear_through(&read.through).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
    journal.append(&paths(1, &["b.txt"])).unwrap();
    assert_eq!(journal.open().unwrap().dirty, paths(1, &["b.txt"]));
}

/// A journal that is gone, or empty, reads as `Unknown`: a power cut took it, and what it held, with the name or
/// the bytes of the file that made it.
#[test]
fn a_journal_that_is_gone_or_empty_forces_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::at(dir.path());
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);
    let read = journal.open().unwrap();
    journal.clear_through(&read.through).unwrap();
    let read = journal.open().unwrap();
    assert_eq!(
        read.dirty,
        Dirty::Unknown,
        "a clear cannot tell a header lost before the save read from one lost after"
    );
    journal.clear_through(&read.through).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
    std::fs::write(dir.path().join(JOURNAL), "").unwrap();
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);
}

/// A damaged header reads as `Unknown`, and an append after it starts the journal again with an `Unknown` first.
#[test]
fn a_damaged_header_forces_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    let path = dir.path().join(JOURNAL);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[5] ^= 0xff;
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);
    journal.append(&paths(1, &["b.txt"])).unwrap();
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);
}

/// Every kind of entry reads back as it was written.
#[test]
fn entries_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
    journal.append(&paths(3, &["dir/ü.txt", "a b"])).unwrap();
    journal.append(&paths(4, &["a b"])).unwrap();
    let mut both = paths(3, &["dir/ü.txt", "a b"]).with(&paths(4, &["a b"]));
    assert_eq!(journal.open().unwrap().dirty, both);
    journal.append(&Dirty::Unknown).unwrap();
    both = Dirty::Unknown;
    assert_eq!(journal.open().unwrap().dirty, both);
}

/// A clear drops nothing of a journal made again since its save read the old one: the new journal has its own id, so
/// numbers that start again cannot be mistaken for the entries the save read.
#[test]
fn a_clear_drops_nothing_of_a_journal_made_again_since_its_read() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    let read = journal.open().unwrap();
    std::fs::remove_file(dir.path().join(JOURNAL)).unwrap();
    journal.append(&paths(1, &["b.txt"])).unwrap();
    journal.clear_through(&read.through).unwrap();
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown, "the Unknown the lost header left is still open");
}

/// A boot name longer than a header holds is cut to fit where the journal is made and where it is read, so the
/// journal still reads as written in this boot.
#[test]
fn a_boot_name_longer_than_a_header_holds_still_reads_as_this_boot() {
    let dir = tempfile::tempdir().unwrap();
    let boot = [b'b'; 300];
    FileJournal::in_boot(dir.path(), &boot).replace(1, 0, &[]).unwrap();
    FileJournal::in_boot(dir.path(), &boot).append(&paths(1, &["a.txt"])).unwrap();
    assert_eq!(FileJournal::in_boot(dir.path(), &boot).open().unwrap().dirty, paths(1, &["a.txt"]));
}

/// An append that cannot have the lock by its deadline leaves a mark and is busy. The mark reads as `Unknown` until a
/// save that read it clears; a mark left after that read stays.
#[test]
fn an_append_past_its_deadline_leaves_a_mark_that_reads_as_unknown_until_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    let busy = |dir: &Path| {
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(LOCK)).unwrap();
        lock.lock().unwrap();
        let soon = Some(std::time::Instant::now() + std::time::Duration::from_millis(50));
        let appended = FileJournal::at(dir).until(soon).append(&paths(1, &["a.txt"]));
        assert!(matches!(appended, Err(Error::Busy(_))), "{appended:?}");
    };
    busy(dir.path());
    let read = journal.open().unwrap();
    assert_eq!(read.dirty, Dirty::Unknown);
    busy(dir.path());
    journal.clear_through(&read.through).unwrap();
    let read = journal.open().unwrap();
    assert_eq!(read.dirty, Dirty::Unknown, "the mark left after the read stays");
    journal.clear_through(&read.through).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
}

/// Where the system names the boot, a power cut can only leave a journal that reads as `Unknown`, so nothing is
/// flushed. Where it names none, every write is made durable: on macOS only a barrier does that.
#[test]
fn the_journal_flushes_only_where_the_boot_is_not_named() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(FileJournal::in_boot(dir.path(), b"a boot").flush(), Flush::Nothing);
    let unnamed = if cfg!(target_vendor = "apple") { Flush::Barrier } else { Flush::Sync };
    assert_eq!(FileJournal::in_boot(dir.path(), b"").flush(), unnamed);
}

/// Making a journal only adds one: a create run again, or one recovery finishes, leaves a journal that is already
/// there as it is, entries and all. The marks directory is made with it.
#[test]
fn making_a_journal_where_one_is_leaves_it_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    assert!(dir.path().join(MARKS).is_dir(), "the marks directory is made with the journal");
    journal.append(&paths(1, &["a.txt"])).unwrap();
    FileJournal::make(dir.path()).unwrap();
    assert_eq!(journal.open().unwrap().dirty, paths(1, &["a.txt"]));
}

/// A journal whose directory is gone reads as `Unknown`, and an append there writes nothing: the loss already says
/// that anything may have changed, and nothing but a copy's creation makes a journal.
#[test]
fn a_journal_whose_directory_is_gone_reads_as_unknown_and_an_append_makes_nothing() {
    let parent = tempfile::tempdir().unwrap();
    let dir = parent.path().join("area");
    std::fs::create_dir(&dir).unwrap();
    let mut journal = FileJournal::make(&dir).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    journal.append(&paths(1, &["b.txt"])).unwrap();
    assert!(!dir.exists(), "an append makes no journal");
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);
}

/// A journal whose marks directory is gone reads as `Unknown`: a mark it held may be gone with it. The save that read
/// so walked the copy, so its clear makes the directory again, and the save after it reads nothing.
#[test]
fn a_journal_without_its_marks_directory_reads_as_unknown_until_the_save_that_read_so_clears() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    std::fs::remove_dir(dir.path().join(MARKS)).unwrap();
    let read = journal.open().unwrap();
    assert_eq!(read.dirty, Dirty::Unknown);
    journal.clear_through(&read.through).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
}
