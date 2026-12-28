//! The stat record: how each file a capture read into a generation's tree looked when it was read, so the next full
//! walk reads only the files whose stat moved since.
//!
//! A file is taken as unchanged only while its inode, size, modification and change times are the ones recorded, and
//! both times are strictly older than the record's `taken`. `taken` is the volume's own stamp, put on the record file
//! after every write the record vouches for, so it comes from the clock and the granularity that stamp the files: a
//! later write is stamped at or after it, and a write in its own tick, which could leave every recorded time as it
//! was, is stamped equal to it and read again. No margin is added for another clock's drift, since none is compared. A
//! capture stamps `taken` as it starts. A build stamps it after its last write and before the exchange puts the
//! generation at the name, recording what it wrote, so the first save after an update reads only what was written
//! since. A record stamped later than the volume's clock now reads was made before the clock went back, and is not
//! trusted.
//!
//! A record is trusted only against the tree it describes, so it never stands in for content it did not see, and only
//! in the boot that wrote it: a power cut can leave a file's new bytes on disk with its old stat, since a data flush
//! need not write the times. A record lost, torn, stale or from another boot costs one full read.
//!
//! The residue is a write that moves no stamp: through a shared mapping (APFS moves neither time until the mapping
//! goes; Linux only at the first write to a page since it was last written back) or through a descriptor opened with
//! `O_NOCMTIME`. While the record holds, a save misses it, and the next update would build from a tree without it. So
//! the scan of this user's other processes that an update or an archive starts with also names each file one of them
//! can write that way, and the generation's next capture reads those whatever the record says. The scan runs beside
//! the live generation's capture and ends before the build, which never keeps a clone of a file it named. In an update
//! that publishes, the capture of the generation the exchange retires reads that file, and one more update publishes
//! what it carried; in an operation that publishes nothing, the save runs again and reads it.
//!
//! What remains is a process the scan cannot see (another user's), or one that starts writing that way after the scan.
//! A write it makes into the live generation before the build clones the file can land in the clone, whose source
//! still matches its record, so the clone is kept and the build's record vouches for those bytes as the target's: the
//! new generation holds bytes no save has, and its record hides them from saves and later clones until the file's stat
//! moves. A write after the clone stays in the generation the update retires. Either way a prune, which never trusts a
//! record and reads every generation whole, saves it into the change.

use std::collections::HashMap;
use std::ffi::CString;
use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;

use super::Stamp;
use super::sys::{self, Dir, Kind, Stat, Time};
use crate::lanes::ids::{GenId, TreeId};
use crate::{Error, Result};

const MAGIC: &[u8; 8] = b"loomstat";
const VERSION: u8 = 2;

/// What a stat shows of a file that a write, a rename over it or a change of mode moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
    kind: Kind,
    ino: u64,
    size: u64,
    mtime: Time,
    ctime: Time,
}

impl Seen {
    pub fn of(stat: &Stat) -> Self {
        Self { kind: stat.kind, ino: stat.ino, size: stat.size, mtime: stat.mtime, ctime: stat.ctime }
    }
}

/// One generation's record: the tree its files were read into, when the reading started on the volume's clock, and
/// how each file looked when read.
#[derive(Debug, PartialEq, Eq)]
pub struct Record {
    pub tree: TreeId,
    pub taken: Time,
    pub files: HashMap<String, Seen>,
}

impl Record {
    /// Whether the file at `path`, as `stat` shows it now, still holds what was read into the record's tree.
    pub fn holds(&self, path: &str, stat: &Stat) -> bool {
        self.files.get(path) == Some(&Seen::of(stat)) && stat.mtime.max(stat.ctime) < self.taken
    }

    fn encode(&self, boot: &[u8]) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.push(VERSION);
        out.extend((boot.len() as u32).to_le_bytes());
        out.extend(boot);
        let tree = self.tree.as_bytes();
        out.extend((tree.len() as u32).to_le_bytes());
        out.extend(tree);
        put_time(&mut out, self.taken);
        out.extend((self.files.len() as u64).to_le_bytes());
        for (path, seen) in &self.files {
            out.extend((path.len() as u32).to_le_bytes());
            out.extend(path.as_bytes());
            out.push(kind_byte(seen.kind));
            out.extend(seen.ino.to_le_bytes());
            out.extend(seen.size.to_le_bytes());
            put_time(&mut out, seen.mtime);
            put_time(&mut out, seen.ctime);
        }
        let crc = crc32fast::hash(&out);
        out.extend(crc.to_le_bytes());
        out
    }

    /// The record `bytes` hold and the boot that wrote it; `None` for anything torn, foreign or of another version.
    fn decode(bytes: &[u8]) -> Option<(Vec<u8>, Record)> {
        let (body, crc) = bytes.split_at_checked(bytes.len().checked_sub(4)?)?;
        if crc32fast::hash(body).to_le_bytes() != crc {
            return None;
        }
        let mut input = Input(body);
        if input.take(MAGIC.len())? != MAGIC || input.take(1)? != [VERSION] {
            return None;
        }
        let boot_len = input.u32()? as usize;
        let boot = input.take(boot_len)?.to_vec();
        let tree_len = input.u32()? as usize;
        let tree = TreeId::new(input.take(tree_len)?).ok()?;
        let taken = input.time()?;
        let count = input.u64()?;
        let mut files = HashMap::new();
        for _ in 0..count {
            let path_len = input.u32()? as usize;
            let path = String::from_utf8(input.take(path_len)?.to_vec()).ok()?;
            let kind = kind_of_byte(input.take(1)?[0])?;
            let seen = Seen { kind, ino: input.u64()?, size: input.u64()?, mtime: input.time()?, ctime: input.time()? };
            files.insert(path, seen);
        }
        input.0.is_empty().then_some((boot, Record { tree, taken, files }))
    }
}

/// The records of one copy's generations, one file each in its area's `stats` directory, and this boot's id. Without
/// a boot id no record is kept or trusted.
pub struct Records<'a> {
    pub dir: &'a Dir,
    pub boot: Option<&'a [u8]>,
}

impl Records<'_> {
    /// Starts a generation's next record and returns the time `stamp` puts on its file.
    pub fn start(&self, generation: GenId, stamp: &Stamp) -> Result<Time> {
        let io = |e| Error::io(format!("start the stat record of {generation}"))(e);
        let file = self.dir.truncate_at(&next_name(generation), 0o600).map_err(io)?;
        stamp(&file).map_err(io)
    }

    /// The generation's record, if there is one, this boot wrote it, it describes `tree`, and it was not stamped later
    /// than `now` on the volume's clock.
    pub fn of(&self, generation: GenId, tree: &TreeId, now: Time) -> Result<Option<Record>> {
        let Some(boot) = self.boot else { return Ok(None) };
        let mut bytes = vec![];
        match self.dir.open_file_at(&name(generation)) {
            Ok(mut file) => {
                file.read_to_end(&mut bytes).map_err(Error::io(format!("read the stat record of {generation}")))?;
            }
            Err(e) if sys::is_missing(&e) => return Ok(None),
            Err(e) => return Err(Error::io(format!("open the stat record of {generation}"))(e)),
        }
        let trusted = |(by, record): &(Vec<u8>, Record)| by == boot && record.tree == *tree && record.taken <= now;
        Ok(Record::decode(&bytes).filter(trusted).map(|(_, record)| record))
    }

    /// Writes a record `start` began in place of the generation's last one. It is not flushed: a record a power cut
    /// tears fails its checksum and is not used.
    pub fn keep(&self, generation: GenId, record: &Record) -> std::io::Result<()> {
        let Some(boot) = self.boot else { return Ok(()) };
        let next = next_name(generation);
        let mut file = self.dir.truncate_at(&next, 0o600)?;
        file.write_all(&record.encode(boot))?;
        sys::rename_at(self.dir, &next, &name(generation))
    }

    /// Removes a generation's records, once the generation is gone.
    pub fn remove(&self, generation: GenId) -> std::io::Result<()> {
        for name in [name(generation), next_name(generation)] {
            match self.dir.unlink_at(&name) {
                Err(e) if !sys::is_missing(&e) => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }
}

/// The volume's time now: `file`'s modification time once the volume has set it to its current time.
pub fn volume_time(file: &std::fs::File) -> std::io::Result<Time> {
    let now = [libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW }; 2];
    let fd = file.as_raw_fd();
    if unsafe { libc::futimens(fd, now.as_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Stat::from(&file.metadata()?).mtime)
}

fn name(generation: GenId) -> CString {
    CString::new(generation.to_string()).expect("digits hold no NUL")
}

fn next_name(generation: GenId) -> CString {
    CString::new(format!("{generation}.next")).expect("digits hold no NUL")
}

fn kind_byte(kind: Kind) -> u8 {
    match kind {
        Kind::File => 0,
        Kind::Symlink => 1,
        Kind::Dir => 2,
        Kind::Special => 3,
    }
}

fn kind_of_byte(byte: u8) -> Option<Kind> {
    [Kind::File, Kind::Symlink, Kind::Dir, Kind::Special].get(usize::from(byte)).copied()
}

fn put_time(out: &mut Vec<u8>, time: Time) {
    out.extend(time.sec.to_le_bytes());
    out.extend(time.nsec.to_le_bytes());
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    fn time(&mut self) -> Option<Time> {
        let sec = i64::from_le_bytes(self.take(8)?.try_into().ok()?);
        let nsec = i64::from_le_bytes(self.take(8)?.try_into().ok()?);
        Some(Time { sec, nsec })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(ino: u64, size: u64, mtime: i64, ctime: i64) -> Stat {
        Stat {
            kind: Kind::File,
            mode: 0o644,
            size,
            ino,
            dev: 1,
            mount: 1,
            mtime: Time { sec: mtime, nsec: 0 },
            ctime: Time { sec: ctime, nsec: 0 },
            blocks: 0,
            nlink: 1,
        }
    }

    fn record() -> Record {
        let files = HashMap::from([("a".to_string(), Seen::of(&stat(7, 3, 100, 100)))]);
        Record { tree: TreeId::new(b"t").unwrap(), taken: Time { sec: 102, nsec: 0 }, files }
    }

    #[test]
    fn a_file_holds_what_was_read_only_with_the_same_stat_and_times_older_than_the_stamp() {
        let record = record();
        assert!(record.holds("a", &stat(7, 3, 100, 100)));
        for (moved, why) in [
            (stat(8, 3, 100, 100), "another inode"),
            (stat(7, 4, 100, 100), "another size"),
            (stat(7, 3, 99, 100), "another modification time"),
            (stat(7, 3, 100, 101), "another change time"),
            (Stat { kind: Kind::Symlink, ..stat(7, 3, 100, 100) }, "another kind"),
        ] {
            assert!(!record.holds("a", &moved), "{why}");
        }
        assert!(!record.holds("b", &stat(7, 3, 100, 100)), "a file the record does not name");
        let just_after = Record { taken: Time { sec: 100, nsec: 1 }, ..record };
        assert!(just_after.holds("a", &stat(7, 3, 100, 100)), "stamped a nanosecond before the record");
        let same_tick = Record { taken: Time { sec: 100, nsec: 0 }, ..just_after };
        assert!(!same_tick.holds("a", &stat(7, 3, 100, 100)), "stamped in the record's own tick");
        assert!(!same_tick.holds("a", &stat(7, 3, 99, 100)), "changed in the record's own tick");
    }

    #[test]
    fn a_kept_record_is_trusted_only_in_the_boot_that_wrote_it_and_against_its_tree() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = Dir::open(scratch.path()).unwrap();
        let records = Records { dir: &dir, boot: Some(b"this boot") };
        let generation = GenId(4);
        let stamp: Stamp = std::sync::Arc::new(volume_time);
        let taken = records.start(generation, &stamp).unwrap();
        assert!(taken.sec > 0, "the volume's clock: {taken:?}");
        let kept = Record { taken, ..record() };
        records.keep(generation, &kept).unwrap();

        let tree = kept.tree.clone();
        assert_eq!(records.of(generation, &tree, taken).unwrap(), Some(kept));
        assert_eq!(records.of(generation, &TreeId::new(b"other").unwrap(), taken).unwrap(), None);
        assert_eq!(records.of(GenId(5), &tree, taken).unwrap(), None, "another generation's");
        let before = Time { sec: taken.sec - 1, ..taken };
        assert_eq!(records.of(generation, &tree, before).unwrap(), None, "stamped before the volume's clock went back");
        let after_a_reboot = Records { dir: &dir, boot: Some(b"next boot") };
        assert_eq!(after_a_reboot.of(generation, &tree, taken).unwrap(), None, "another boot's");
        let no_boot_id = Records { dir: &dir, boot: None };
        assert_eq!(no_boot_id.of(generation, &tree, taken).unwrap(), None, "a boot that cannot be told apart");
        records.remove(generation).unwrap();
        assert_eq!(records.of(generation, &tree, taken).unwrap(), None);
        assert_eq!(std::fs::read_dir(scratch.path()).unwrap().count(), 0, "nothing of it is left");
    }

    #[test]
    fn a_record_reads_back_and_a_torn_or_foreign_one_is_refused() {
        let record = record();
        let bytes = record.encode(b"boot");
        assert_eq!(Record::decode(&bytes), Some((b"boot".to_vec(), record)));
        for cut in [0, 1, bytes.len() / 2, bytes.len() - 1] {
            assert_eq!(Record::decode(&bytes[..cut]), None, "cut at {cut}");
        }
        let mut flipped = bytes.clone();
        flipped[12] ^= 1;
        assert_eq!(Record::decode(&flipped), None);
    }
}
