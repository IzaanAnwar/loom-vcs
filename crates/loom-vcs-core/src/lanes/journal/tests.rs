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
    save.clear_through(read.through).unwrap();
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
        save.clear_through(read.through).unwrap();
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
    journal.clear_through(read.through).unwrap();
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
    journal.clear_through(read.through).unwrap();
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);
}

/// Entry numbers keep growing across clears, so a clear never drops an entry appended after the read it clears for.
#[test]
fn entry_numbers_keep_growing_across_clears() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    let first = journal.open().unwrap().through;
    journal.clear_through(first).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
    journal.append(&paths(1, &["b.txt"])).unwrap();
    assert!(journal.open().unwrap().through > first);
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
    journal.clear_through(read.through).unwrap();
    assert!(journal.open().unwrap().dirty.is_nothing());
    journal.append(&paths(1, &["d.txt"])).unwrap();
    assert_eq!(journal.open().unwrap().dirty, paths(1, &["d.txt"]));
}

/// A journal written in another boot reads as `Unknown`, since a plain flush may not have reached the disk
/// before the power went; the clear after the walk starts it again in this boot.
#[test]
fn a_journal_from_another_boot_forces_unknown() {
    let dir = tempfile::tempdir().unwrap();
    durable::write_atomic(&dir.path().join(JOURNAL), &header(0, b"before")).unwrap();
    FileJournal::in_boot(dir.path(), b"before").append(&paths(1, &["a.txt"])).unwrap();
    let mut journal = FileJournal::in_boot(dir.path(), b"after");
    let read = journal.open().unwrap();
    assert_eq!(read.dirty, Dirty::Unknown);
    journal.clear_through(read.through).unwrap();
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
    journal.clear_through(read.through).unwrap();
    let read = journal.open().unwrap();
    assert_eq!(
        read.dirty,
        Dirty::Unknown,
        "a clear cannot tell a header lost before the save read from one lost after"
    );
    journal.clear_through(read.through).unwrap();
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
    assert_eq!(journal.open().unwrap(), Open { dirty: Dirty::nothing(), through: 0 });
    journal.append(&paths(3, &["dir/ü.txt", "a b"])).unwrap();
    journal.append(&paths(4, &["a b"])).unwrap();
    let mut both = paths(3, &["dir/ü.txt", "a b"]).with(&paths(4, &["a b"]));
    assert_eq!(journal.open().unwrap().dirty, both);
    journal.append(&Dirty::Unknown).unwrap();
    both = Dirty::Unknown;
    assert_eq!(journal.open().unwrap().dirty, both);
}
