//! `provenance.log`: an append-only log of `{commit id, attributes}` records, one per commit the store writes.
//!
//! Provenance never goes into a commit (it would change the commit's git id and leak into git), so it lives beside
//! the commits. A record is appended in the same transaction as its commit and flushed with it.
//!
//! Record layout, little endian: `"LVP1"`, `u32` payload length, `u32` CRC-32 of the payload, payload. The payload is
//! `u8` id length, the id, `u32` attribute count, then each key and value as `u32` length plus UTF-8 bytes.
//!
//! A crash mid-append leaves a torn tail. Readers skip bytes that do not form a valid record and resynchronise at the
//! next one, so later appends after a torn tail stay readable. Recovery copies a torn tail into `torn/` for
//! inspection; the log itself is never truncated.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::error::{Error, Result};

const MAGIC: &[u8; 4] = b"LVP1";
const HEADER: usize = 12;
/// Records larger than this are taken as corruption.
const MAX_PAYLOAD: usize = 16 * 1024 * 1024;

pub(crate) type Attributes = BTreeMap<String, String>;

fn encode(id: &[u8], attrs: &Attributes) -> Vec<u8> {
    let mut payload = vec![u8::try_from(id.len()).unwrap_or(u8::MAX)];
    payload.extend_from_slice(id);
    payload.extend_from_slice(&u32::try_from(attrs.len()).unwrap_or(u32::MAX).to_le_bytes());
    for (k, v) in attrs {
        for s in [k, v] {
            payload.extend_from_slice(&u32::try_from(s.len()).unwrap_or(u32::MAX).to_le_bytes());
            payload.extend_from_slice(s.as_bytes());
        }
    }
    let mut record = Vec::with_capacity(HEADER + payload.len());
    record.extend_from_slice(MAGIC);
    record.extend_from_slice(&u32::try_from(payload.len()).unwrap_or(u32::MAX).to_le_bytes());
    record.extend_from_slice(&crc32fast::hash(&payload).to_le_bytes());
    record.extend_from_slice(&payload);
    record
}

fn decode_payload(payload: &[u8]) -> Option<(Vec<u8>, Attributes)> {
    let mut at = 0;
    let mut take = |n: usize| -> Option<&[u8]> {
        let s = payload.get(at..at + n)?;
        at += n;
        Some(s)
    };
    let id_len = *take(1)?.first()? as usize;
    let id = take(id_len)?.to_vec();
    let count = u32::from_le_bytes(take(4)?.try_into().ok()?);
    let mut attrs = Attributes::new();
    for _ in 0..count {
        let mut pair = [String::new(), String::new()];
        for s in &mut pair {
            let len = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
            *s = String::from_utf8(take(len)?.to_vec()).ok()?;
        }
        let [k, v] = pair;
        attrs.insert(k, v);
    }
    (at == payload.len()).then_some((id, attrs))
}

/// The valid record at `at`, and where the next one starts.
fn record_at(buf: &[u8], at: usize) -> Option<((Vec<u8>, Attributes), usize)> {
    let header = buf.get(at..at + HEADER)?;
    if &header[..4] != MAGIC {
        return None;
    }
    let len = u32::from_le_bytes(header[4..8].try_into().ok()?) as usize;
    if len > MAX_PAYLOAD {
        return None;
    }
    let crc = u32::from_le_bytes(header[8..12].try_into().ok()?);
    let payload = buf.get(at + HEADER..at + HEADER + len)?;
    if crc32fast::hash(payload) != crc {
        return None;
    }
    Some((decode_payload(payload)?, at + HEADER + len))
}

/// What a scan of the log found.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    pub(crate) records: Vec<(Vec<u8>, Attributes)>,
    /// Byte ranges that are not valid records: torn appends or damage.
    pub(crate) torn: Vec<std::ops::Range<usize>>,
}

/// Whether `bytes`, found where a record should be, are what a crash leaves of one: its first part, or the file's new
/// length without its content, which reads as zeros.
pub(crate) fn cut_short(bytes: &[u8]) -> bool {
    let written = bytes.iter().rposition(|b| *b != 0).map_or(&bytes[..0], |last| &bytes[..=last]);
    let started = written.iter().zip(MAGIC).all(|(a, b)| a == b);
    let whole = |len: &[u8; 4]| HEADER.saturating_add(u32::from_le_bytes(*len) as usize);
    started && bytes.get(4..8).and_then(|len| len.try_into().ok()).is_none_or(|len| whole(len) > written.len())
}

pub(crate) fn scan(buf: &[u8]) -> Scan {
    let mut out = Scan::default();
    let mut at = 0;
    let mut bad_from = None;
    while at < buf.len() {
        match record_at(buf, at) {
            Some((record, next)) => {
                if let Some(from) = bad_from.take() {
                    out.torn.push(from..at);
                }
                out.records.push(record);
                at = next;
            }
            None => {
                bad_from.get_or_insert(at);
                at += 1;
            }
        }
    }
    if let Some(from) = bad_from {
        out.torn.push(from..buf.len());
    }
    out
}

#[derive(Debug)]
pub(crate) struct ProvenanceLog {
    path: PathBuf,
    /// Records read so far, by commit id (the first record for an id wins: it is the commit's writer), and how far
    /// into the file they were read.
    index: Mutex<(u64, HashMap<Vec<u8>, Attributes>)>,
}

impl ProvenanceLog {
    pub(crate) const FILE: &'static str = "provenance.log";

    pub(crate) fn new(root: &Path) -> Self {
        Self { path: root.join(Self::FILE), index: Mutex::new((0, HashMap::new())) }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Appends one record in a single write, so concurrent appenders never interleave inside a record.
    pub(crate) fn append(&self, id: &[u8], attrs: &Attributes) -> Result<()> {
        let record = encode(id, attrs);
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(Error::io(self.path.display()))?;
        f.write_all(&record).map_err(Error::io(self.path.display()))
    }

    /// The attributes recorded for a commit, reading only what was appended since the last lookup; `None` for a
    /// commit this store did not write. The store makes the log when it is made, so a log that is gone was lost, and
    /// who wrote each commit is unknown: an error, never "not this store's".
    pub(crate) fn get(&self, id: &[u8]) -> Result<Option<Attributes>> {
        let mut guard = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let (read_to, index) = &mut *guard;
        if let Some(found) = index.get(id) {
            return Ok(Some(found.clone()));
        }
        let mut f = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NotFound(format!(
                    "the provenance log {}: it is made with the store, so it was lost",
                    self.path.display()
                )));
            }
            Err(e) => return Err(Error::io(self.path.display())(e)),
        };
        f.seek(SeekFrom::Start(*read_to)).map_err(Error::io(self.path.display()))?;
        let mut buf = vec![];
        f.read_to_end(&mut buf).map_err(Error::io(self.path.display()))?;
        let found = scan(&buf);
        // Stop before a trailing invalid range: it may be an append still in flight, read again next time.
        let complete = match found.torn.last() {
            Some(r) if r.end == buf.len() => r.start,
            _ => buf.len(),
        };
        for (rid, attrs) in found.records {
            index.entry(rid).or_insert(attrs);
        }
        *read_to += complete as u64;
        Ok(index.get(id).cloned())
    }

    /// Copies a torn tail (an append cut short by a crash) into `torn_dir`, leaving the log as it is. Returns the
    /// tail's length.
    pub(crate) fn set_aside_torn_tail(&self, torn_dir: &Path) -> Result<usize> {
        let buf = match std::fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(Error::io(self.path.display())(e)),
        };
        let found = scan(&buf);
        let Some(tail) = found.torn.last().filter(|r| r.end == buf.len()) else { return Ok(0) };
        std::fs::create_dir_all(torn_dir).map_err(Error::io(torn_dir.display()))?;
        let out = torn_dir.join(format!("{}.{}", Self::FILE, tail.start));
        // Written whole or not at all, and rewritten when an earlier attempt died part way.
        if std::fs::read(&out).ok().as_deref() != Some(&buf[tail.clone()]) {
            super::durable::write_atomic(&out, &buf[tail.clone()])?;
        }
        Ok(tail.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(actor: &str) -> Attributes {
        [("actor".to_string(), actor.to_string()), ("via".to_string(), "test".to_string())].into()
    }

    #[test]
    fn records_read_back_and_the_first_writer_of_a_commit_wins() {
        let dir = tempfile::tempdir().unwrap();
        let log = ProvenanceLog::new(dir.path());
        log.append(b"c1", &attrs("a")).unwrap();
        log.append(b"c2", &attrs("b")).unwrap();
        log.append(b"c1", &attrs("late")).unwrap();
        assert_eq!(log.get(b"c1").unwrap(), Some(attrs("a")));
        assert_eq!(log.get(b"c2").unwrap(), Some(attrs("b")));
        assert_eq!(log.get(b"c3").unwrap(), None);
        // Appends made after a lookup are found by the next one.
        log.append(b"c3", &attrs("c")).unwrap();
        assert_eq!(ProvenanceLog::new(dir.path()).get(b"c3").unwrap(), Some(attrs("c")));
        assert_eq!(log.get(b"c3").unwrap(), Some(attrs("c")));
    }

    #[test]
    fn a_torn_append_is_set_aside_and_records_after_it_stay_readable() {
        let dir = tempfile::tempdir().unwrap();
        let log = ProvenanceLog::new(dir.path());
        log.append(b"c1", &attrs("a")).unwrap();
        let whole = encode(b"c2", &attrs("b"));
        let mut f = std::fs::OpenOptions::new().append(true).open(log.path()).unwrap();
        f.write_all(&whole[..whole.len() / 2]).unwrap();
        drop(f);
        let before = std::fs::read(log.path()).unwrap();
        let torn = dir.path().join("torn");
        assert_eq!(log.set_aside_torn_tail(&torn).unwrap(), whole.len() / 2);
        assert_eq!(std::fs::read(log.path()).unwrap(), before, "the log is never truncated");
        assert_eq!(std::fs::read_dir(&torn).unwrap().count(), 1);
        log.append(b"c3", &attrs("c")).unwrap();
        let fresh = ProvenanceLog::new(dir.path());
        assert_eq!(fresh.get(b"c1").unwrap(), Some(attrs("a")));
        assert_eq!(fresh.get(b"c2").unwrap(), None);
        assert_eq!(fresh.get(b"c3").unwrap(), Some(attrs("c")));
        let scanned = scan(&std::fs::read(log.path()).unwrap());
        assert_eq!(scanned.records.len(), 2);
        assert_eq!(scanned.torn.len(), 1);
    }

    #[test]
    fn a_damaged_record_is_skipped_not_misread() {
        let mut buf = encode(b"c1", &attrs("a"));
        let second = encode(b"c2", &attrs("b"));
        let flip = buf.len() - 1;
        buf[flip] ^= 0xff;
        buf.extend_from_slice(&second);
        let scanned = scan(&buf);
        assert_eq!(scanned.records, vec![(b"c2".to_vec(), attrs("b"))]);
        assert_eq!(scanned.torn, vec![0..second.len()]);
    }

    #[test]
    fn an_append_cut_short_is_told_from_damage() {
        let record = encode(&[7; 20], &attrs("a"));
        for cut in 0..record.len() {
            assert!(cut_short(&record[..cut]), "{cut} bytes");
            let mut zeros = record[..cut].to_vec();
            zeros.resize(record.len(), 0);
            assert!(cut_short(&zeros) || zeros == record, "{cut} bytes, then zeros");
        }
        for byte in [0, 9, 30] {
            let mut damaged = record.clone();
            damaged[byte] ^= 1;
            assert!(!cut_short(&damaged), "byte {byte}");
        }
    }
}
