use std::collections::BTreeSet;
use std::fs::OpenOptions;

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

/// A torn tail reads as `Unknown`, since the entry it held may be lost. That read resets the journal, which reads as
/// `Unknown` until the save that reset it clears, and then holds only what was appended since.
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
/// before the power went; the read resets it in this boot.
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
/// the bytes of the file that made it. Only the save that read so walks: once it clears, the journal reads nothing.
#[test]
fn a_journal_that_is_gone_or_empty_forces_unknown_for_one_save() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::at(dir.path());
    let losses: [fn(&Path); 2] = [|_| {}, |dir| std::fs::write(dir.join(JOURNAL), "").unwrap()];
    for lose in losses {
        lose(dir.path());
        let read = journal.open().unwrap();
        assert_eq!(read.dirty, Dirty::Unknown);
        journal.clear_through(&read.through).unwrap();
        assert!(journal.open().unwrap().dirty.is_nothing());
    }
}

/// A damaged header reads as `Unknown`, and an append after the read that reset it still reads as `Unknown` with it.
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
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown, "the lost journal still reads as Unknown");
}

/// A boot name longer than a header holds is cut to fit where the journal is made and where it is read, so the
/// journal still reads as written in this boot.
#[test]
fn a_boot_name_longer_than_a_header_holds_still_reads_as_this_boot() {
    let dir = tempfile::tempdir().unwrap();
    let boot = [b'b'; 300];
    FileJournal::in_boot(dir.path(), &boot).made().unwrap();
    FileJournal::in_boot(dir.path(), &boot).append(&paths(1, &["a.txt"])).unwrap();
    assert_eq!(FileJournal::in_boot(dir.path(), &boot).open().unwrap().dirty, paths(1, &["a.txt"]));
}

/// An append that cannot have the lock by its deadline takes the journal's trust away and is busy. The journal reads as
/// `Unknown`; the save that read so reset it, so once that save clears, the journal reads only what came after.
#[test]
fn an_append_past_its_deadline_leaves_the_journal_unknown_until_the_save_that_read_so_clears() {
    let (_root, dir) = journal_dir();
    let mut journal = FileJournal::at(&dir);
    timed_out_append(&dir, "a.txt");
    let read = journal.open().unwrap();
    assert_eq!(read.dirty, Dirty::Unknown);
    journal.append(&paths(1, &["b.txt"])).unwrap();
    journal.clear_through(&read.through).unwrap();
    assert_eq!(journal.open().unwrap().dirty, paths(1, &["b.txt"]));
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
/// there as it is, entries and all.
#[test]
fn making_a_journal_where_one_is_leaves_it_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = FileJournal::make(dir.path()).unwrap();
    journal.append(&paths(1, &["a.txt"])).unwrap();
    FileJournal::make(dir.path()).unwrap();
    assert_eq!(journal.open().unwrap().dirty, paths(1, &["a.txt"]));
}

/// A journal whose directory is gone reads as `Unknown`, and an append there writes nothing: the loss already says
/// that anything may have changed. Only the save that reads so makes the directory again, and resets the journal.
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

/// A journal whose token is gone, holds something else, or names another journal reads as `Unknown`. The read
/// resets it under an id it did not see, and the save that read so is the only one that walks.
#[test]
fn a_journal_its_token_does_not_vouch_for_reads_as_unknown_for_one_save() {
    /// What `journal.ok` holds instead, for the journal with that id; `None` removes it.
    type Token = fn(u64) -> Option<Vec<u8>>;
    let tokens: [Token; 4] = [
        |_| None,
        |_| Some(vec![]),
        |id| Some(id.to_be_bytes()[..4].to_vec()),
        |id| Some((id ^ 1).to_be_bytes().to_vec()),
    ];
    for token in tokens {
        let (_root, dir) = journal_dir();
        let mut journal = FileJournal::at(&dir);
        journal.append(&paths(1, &["a.txt"])).unwrap();
        let id = journal.open().unwrap().through.journal.unwrap();
        match token(id) {
            None => std::fs::remove_file(dir.join(TOKEN)).unwrap(),
            Some(bytes) => std::fs::write(dir.join(TOKEN), bytes).unwrap(),
        }
        let read = journal.open().unwrap();
        assert_eq!(read.dirty, Dirty::Unknown);
        assert_ne!(read.through.journal, Some(id), "a reset takes an id it did not read");
        journal.clear_through(&read.through).unwrap();
        assert!(journal.open().unwrap().dirty.is_nothing());
    }
}

/// A hook that finds the journal untrusted appends nothing and removes the token: should a power cut undo the loss
/// that made it untrusted, the journal still reads as `Unknown`.
#[test]
fn an_append_to_an_untrusted_journal_removes_its_token() {
    let (_root, dir) = journal_dir();
    let lost = std::fs::read(dir.join(JOURNAL)).unwrap();
    std::fs::remove_file(dir.join(JOURNAL)).unwrap();
    FileJournal::at(&dir).append(&paths(1, &["a.txt"])).unwrap();
    assert!(!dir.join(TOKEN).exists());
    std::fs::write(dir.join(JOURNAL), lost).unwrap();
    assert!(covers(&dir, "a.txt"));
}

/// A read that cannot reset an untrusted journal, here in a directory it may not write, reads as `Unknown` with
/// nothing to clear: the save walks, and the journal stays untrusted for the next one.
#[cfg(unix)]
#[test]
fn a_read_that_cannot_reset_the_journal_walks_and_clears_nothing() {
    use std::os::unix::fs::PermissionsExt as _;
    let (_root, dir) = journal_dir();
    std::fs::remove_file(dir.join(TOKEN)).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let mut journal = FileJournal::at(&dir);
    let read = journal.open().unwrap();
    journal.clear_through(&read.through).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(read.unreadable.is_some(), "a read that walks says why");
    assert_eq!((read.dirty, read.through.journal), (Dirty::Unknown, None));
    assert_eq!(journal.open().unwrap().dirty, Dirty::Unknown);
}

/// A link in place of the journal's directory is refused: an append through it fails, and a read through it walks.
/// On Windows the link is a junction, which anyone may make.
#[test]
fn a_link_in_place_of_the_journal_directory_is_refused() {
    let (root, dir) = journal_dir();
    let link = root.path().join("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&dir, &link).unwrap();
    #[cfg(windows)]
    {
        let made = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&dir).output();
        let made = made.unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    let mut journal = FileJournal::at(&link);
    assert!(journal.append(&paths(1, &["a.txt"])).is_err());
    let read = journal.open().unwrap();
    assert_eq!(read.through.journal, None);
    assert!(read.unreadable.is_some_and(|why| !why.is_empty()), "a read that walks says why");
}

/// The journal's lock held, as another process's append or clear holds it, until dropped.
struct Held {
    release: Option<std::sync::mpsc::Sender<()>>,
    holder: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.release.take());
        let _ended = self.holder.take().map(std::thread::JoinHandle::join);
    }
}

/// Takes the journal's lock the way its own steps do, and holds it until the returned value is dropped.
fn hold_lock(dir: &Path) -> Held {
    let (held, taken) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let journal = FileJournal::at(dir);
    let holder = std::thread::spawn(move || {
        let _held = journal.locked(|_| {
            held.send(()).unwrap();
            let _ = released.recv();
            Ok(())
        });
    });
    taken.recv().expect("the journal's lock was taken");
    Held { release: Some(release), holder: Some(holder) }
}

fn soon() -> Option<Instant> {
    Some(Instant::now() + std::time::Duration::from_millis(50))
}

/// An append of `name` that cannot have the lock by its deadline.
fn timed_out_append(dir: &Path, name: &str) {
    let _held = hold_lock(dir);
    let appended = FileJournal::at(dir).until(soon()).append(&paths(1, &[name]));
    assert!(matches!(appended, Err(Error::Busy(_))), "{appended:?}");
}

/// Every path under `dir`, deepest first, so each can be removed in turn.
fn paths_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = vec![];
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(paths_under(&path));
        }
        found.push(path);
    }
    found.sort();
    found.reverse();
    found
}

fn remove(path: &Path) -> std::io::Result<()> {
    if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) }
}

/// Removes the `nth` path under `dir`, deepest first; false when there are not that many.
fn lose_nth(dir: &Path, nth: usize) -> bool {
    let Some(path) = paths_under(dir).into_iter().nth(nth) else { return false };
    remove(&path).unwrap();
    true
}

/// Whether a read of the journal now would save `name`.
fn covers(dir: &Path, name: &str) -> bool {
    FileJournal::at(dir).open().unwrap().dirty.covers(&paths(1, &[name]))
}

/// A journal's directory, with a parent of its own that a test may move.
fn journal_dir() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("parent").join("area");
    FileJournal::make(&dir).unwrap();
    (root, dir)
}

/// A save reads after a path under the journal's directory is lost, and walks; an append past its deadline comes
/// while it walks, then another path there is lost. The save's clear leaves the append's path to be saved: the append
/// came after the save read, so only a later read may drop it.
#[test]
fn an_append_past_its_deadline_during_a_walk_survives_a_loss_before_and_after_it() {
    for before in 0..8 {
        for after in 0..8 {
            let (_root, dir) = journal_dir();
            if !lose_nth(&dir, before) {
                continue;
            }
            let mut save = FileJournal::at(&dir);
            let read = save.open().unwrap();
            timed_out_append(&dir, "f.txt");
            if !lose_nth(&dir, after) {
                continue;
            }
            save.clear_through(&read.through).unwrap();
            assert!(covers(&dir, "f.txt"), "lost path {before} before the read and path {after} after the append");
        }
    }
}

/// After an append past its deadline, losing any one path under the journal's directory, or a directory there made
/// again empty, as a killed append would leave it, still leaves the appended path to be saved.
#[test]
fn an_append_past_its_deadline_survives_any_one_path_under_its_directory_lost() {
    for nth in 0..8 {
        for made_again in [false, true] {
            let (_root, dir) = journal_dir();
            timed_out_append(&dir, "e.txt");
            let Some(path) = paths_under(&dir).into_iter().nth(nth) else { continue };
            let was_dir = path.is_dir();
            remove(&path).unwrap();
            if made_again && was_dir {
                std::fs::create_dir(&path).unwrap();
            }
            assert!(covers(&dir, "e.txt"), "{} lost, made again empty: {made_again}", path.display());
        }
    }
}

/// While one process holds the journal's lock, deleting what can be deleted under the journal's directory never lets
/// a second appender have the lock as well: it would write into a journal the holder is about to replace.
#[test]
fn a_second_appender_never_has_the_lock_while_it_is_held_whatever_is_deleted() {
    let (_root, dir) = journal_dir();
    let _held = hold_lock(&dir);
    for path in paths_under(&dir) {
        let _refused_while_held = remove(&path);
    }
    let appended = FileJournal::at(&dir).until(soon()).append(&paths(1, &["f.txt"]));
    assert!(matches!(appended, Err(Error::Busy(_))), "a second appender had the lock: {appended:?}");
}

/// On Windows the held lock pins the journal's directory: it cannot be removed, moved, or moved with its parent while
/// held, so every step of the holder reaches the directory it locked.
#[cfg(windows)]
#[test]
fn a_held_lock_pins_the_journal_directory_and_its_parent() {
    let (root, dir) = journal_dir();
    let parent = dir.parent().unwrap().to_path_buf();
    let held = hold_lock(&dir);
    let moved = std::fs::rename(&dir, parent.join("moved"));
    let parent_moved = std::fs::rename(&parent, root.path().join("moved"));
    let removed = std::fs::remove_dir_all(&dir);
    drop(held);
    assert!(moved.is_err(), "the directory moved while held");
    assert!(parent_moved.is_err(), "its parent moved while held");
    assert!(removed.is_err(), "the directory was removed while held");
}

/// Every system loom-vcs ships on names its boot, the same each time it is asked.
#[test]
fn every_shipped_system_names_its_boot_the_same_each_time() {
    let boot = boot_id();
    assert!(!boot.is_empty(), "the boot is not named");
    assert_eq!(boot, boot_id());
}

/// Windows names its boot by 128 random bits in a volatile registry key. Windows keeps such a key in memory only, so
/// the name cannot outlive the boot. Another process reads the same name.
#[cfg(windows)]
#[test]
fn windows_names_its_boot_by_a_volatile_key_that_every_process_reads_alike() {
    let boot = String::from_utf8(boot_id()).unwrap();
    assert_eq!(boot.len(), 32, "{boot:?}");
    let reg = |args: &[&str]| std::process::Command::new("reg").args(args).output().unwrap();
    let key = r"HKCU\Software\loom-vcs-boot";
    let read = reg(&["query", key, "/v", "id"]);
    let text = String::from_utf8_lossy(&read.stdout).into_owned();
    let named =
        text.lines().find(|line| line.trim_start().starts_with("id ")).and_then(|line| line.split_whitespace().last());
    assert_eq!(named, Some(boot.as_str()), "another process reads: {text}");
    // A volatile key may have no child kept on disk, which is what `reg add` makes.
    let child = format!(r"{key}\probe");
    let added = reg(&["add", &child, "/f"]);
    if added.status.success() {
        reg(&["delete", &child, "/f"]);
    }
    assert!(!added.status.success(), "the key is kept on disk, so the name could outlive the boot");
}

/// A process that reads the boot's name between the first process making the key and writing it tries again, and one
/// that finds no name reads again the next time it is asked. Only a name is kept, so every process ends up with the
/// same one and their journals agree.
#[cfg(windows)]
#[test]
fn windows_reads_the_boot_name_again_until_it_finds_one_and_then_keeps_it() {
    use super::windows_boot::Remembered;
    let name = |c: char| c.to_string().repeat(32);
    let mut answers = [None, None, Some(name('a'))].into_iter();
    assert_eq!(Remembered::new().get_or_read(|| answers.next().flatten()), Some(name('a')), "written while read");
    let unnamed = Remembered::new();
    assert_eq!(unnamed.get_or_read(|| None), None);
    assert_eq!(unnamed.get_or_read(|| Some(name('b'))), Some(name('b')), "no name is never kept");
    assert_eq!(unnamed.get_or_read(|| Some(name('c'))), Some(name('b')), "a name is kept");
}

/// A directory flush reaches the disk on every platform, and one whose directory is gone flushes the nearest above.
#[test]
fn a_directory_flush_works_on_every_platform_even_once_the_directory_is_gone() {
    let (_root, dir) = journal_dir();
    Dir::open(&dir).unwrap().sync(Flush::Sync).unwrap();
    sync_path(&dir.join("gone").join("deeper"), Flush::Sync).unwrap();
}

/// An append that cannot reach the journal, here for want of permission on its directory or on the file, fails. Where
/// the directory still lets it, it also takes the journal's trust away, so the journal reads as `Unknown`.
#[cfg(unix)]
#[test]
fn an_append_that_cannot_reach_its_journal_fails_and_takes_its_trust_where_it_can() {
    use std::os::unix::fs::PermissionsExt as _;
    let set = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    for target in ["", JOURNAL] {
        let (_root, dir) = journal_dir();
        let path = dir.join(target);
        let was = std::fs::metadata(&path).unwrap().permissions().mode();
        set(&path, 0o000);
        let appended = FileJournal::at(&dir).until(soon()).append(&paths(1, &["f.txt"]));
        set(&path, was);
        assert!(appended.is_err(), "{target:?} unreadable: the append reported success");
        if target == JOURNAL {
            assert!(covers(&dir, "f.txt"), "the journal unreadable: its token stayed");
        }
    }
}

/// Making the journal again over one that lost its trust, as a create run again would, leaves it reading as
/// `Unknown`: only a save that walks may trust it again.
#[test]
fn making_a_journal_again_over_one_that_lost_its_trust_leaves_it_unknown() {
    let (_root, dir) = journal_dir();
    timed_out_append(&dir, "f.txt");
    for path in paths_under(&dir).into_iter().filter(|path| *path != dir.join(JOURNAL)) {
        remove(&path).unwrap();
    }
    FileJournal::make(&dir).unwrap();
    assert!(covers(&dir, "f.txt"));
}
