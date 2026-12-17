//! Copying git objects from a clone into the store's own git repository without running git on the clone.
//!
//! A clone belongs to the person (or to an agent that wrote it), so the `git` program never runs there: its
//! configuration and hooks are not loom-vcs's. The objects are read with gix, which runs nothing, and streamed into
//! the store's git repository as one pack, which `git index-pack` checks and installs there. Every object is copied
//! byte for byte, so every id stays the same.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;

use gix::objs::Kind;

use crate::error::{EngineContext as _, Error, Result};
use crate::git_cmd;

/// A writer that hashes everything written through it, for the pack's trailing checksum.
struct Hashing<W> {
    inner: W,
    hasher: gix::hash::Hasher,
}

impl<W: std::io::Write> std::io::Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn engine(context: &str, message: impl std::fmt::Display) -> Error {
    Error::Engine { context: context.into(), message: message.to_string() }
}

/// The objects reachable from `tip` in `source` that `bridge` lacks. With `trust`, a commit or tree the bridge already
/// has is taken to bring everything under it, as every copy into the bridge is complete; without it, everything is
/// listed.
fn missing_objects(
    source: &gix::Repository,
    bridge: &gix::Repository,
    tip: gix::ObjectId,
    trust: bool,
) -> Result<Vec<(gix::ObjectId, Kind)>> {
    let hash = source.object_hash();
    let has = |id| trust && bridge.has_object(id);
    let mut seen = HashSet::new();
    let mut out = vec![];
    let mut commits = vec![tip];
    let mut trees = vec![];
    while let Some(id) = commits.pop() {
        if !seen.insert(id) || has(id) {
            continue;
        }
        let object = source.find_object(id).ctx("reading a commit from the clone")?;
        if object.kind != Kind::Commit {
            return Err(engine("reading the clone", format!("{id} is a {}, not a commit", object.kind)));
        }
        let mut iter = gix::objs::CommitRefIter::from_bytes(&object.data, hash);
        trees.push(iter.tree_id().map_err(|e| engine("parsing a commit from the clone", e))?);
        commits.extend(iter.parent_ids());
        out.push((id, Kind::Commit));
    }
    while let Some(id) = trees.pop() {
        if !seen.insert(id) || has(id) {
            continue;
        }
        let object = source.find_object(id).ctx("reading a tree from the clone")?;
        for entry in gix::objs::TreeRefIter::from_bytes(&object.data, hash) {
            let entry = entry.map_err(|e| engine("parsing a tree from the clone", e))?;
            let oid = entry.oid.to_owned();
            if entry.mode.is_tree() {
                trees.push(oid);
            } else if entry.mode.is_commit() {
                // A submodule's commit lives in the submodule's own repository.
            } else if seen.insert(oid) && !has(oid) {
                out.push((oid, Kind::Blob));
            }
        }
        out.push((id, Kind::Tree));
    }
    Ok(out)
}

/// The header of one pack entry: its type and its uncompressed size, as git encodes them.
fn entry_header(kind: Kind, size: usize) -> Vec<u8> {
    let kind: u8 = match kind {
        Kind::Commit => 1,
        Kind::Tree => 2,
        Kind::Blob => 3,
        Kind::Tag => 4,
    };
    let mut size = size as u64;
    let mut byte = (kind << 4) | (size & 0x0f) as u8;
    size >>= 4;
    let mut out = vec![];
    while size != 0 {
        out.push(byte | 0x80);
        byte = (size & 0x7f) as u8;
        size >>= 7;
    }
    out.push(byte);
    out
}

/// Copies every object reachable from `tip` in the clone `source` that the store's git repository at `git_dir`
/// lacks, as one pack installed by `git index-pack` on the store's repository (`trust` is `missing_objects`'s). Returns
/// how many objects were copied.
pub(crate) fn copy_reachable(
    source: &gix::Repository,
    git_dir: &Path,
    tip: gix::ObjectId,
    trust: bool,
) -> Result<usize> {
    let bridge = gix::open_opts(git_dir, gix::open::Options::isolated()).ctx("opening the store's git repository")?;
    let objects = missing_objects(source, &bridge, tip, trust)?;
    if objects.is_empty() {
        return Ok(0);
    }
    let mut cmd = git_cmd::command(git_dir)?;
    cmd.args(["index-pack", "--stdin"]);
    cmd.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let out = crate::fault::journal_git(git_dir, || {
        let mut child = cmd.spawn().map_err(Error::io("running git index-pack"))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let written = write_pack(source, &objects, std::io::BufWriter::new(stdin));
        let out = child.wait_with_output().map_err(Error::io("running git index-pack"))?;
        written.map(|()| out)
    })?;
    if !out.status.success() {
        return Err(engine("installing the copied objects", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(objects.len())
}

fn write_pack(source: &gix::Repository, objects: &[(gix::ObjectId, Kind)], inner: impl std::io::Write) -> Result<()> {
    let io = |e: std::io::Error| engine("writing the pack of copied objects", e);
    let mut out = Hashing { inner, hasher: gix::hash::hasher(source.object_hash()) };
    let count = u32::try_from(objects.len()).map_err(|e| engine("counting objects", e))?;
    out.write_all(b"PACK").map_err(io)?;
    out.write_all(&2u32.to_be_bytes()).map_err(io)?;
    out.write_all(&count.to_be_bytes()).map_err(io)?;
    for (id, kind) in objects {
        let object = source.find_object(*id).ctx("reading an object from the clone")?;
        if object.kind != *kind {
            return Err(engine("reading the clone", format!("{id} is a {}, expected a {kind}", object.kind)));
        }
        out.write_all(&entry_header(*kind, object.data.len())).map_err(io)?;
        let mut zlib = gix::zlib::stream::deflate::Write::new(&mut out, gix::zlib::Compression::BEST_SPEED);
        zlib.write_all(&object.data).map_err(io)?;
        zlib.flush().map_err(io)?;
    }
    let Hashing { mut inner, hasher } = out;
    let checksum = hasher.try_finalize().map_err(|e| engine("hashing the pack", e))?;
    inner.write_all(checksum.as_bytes()).map_err(io)?;
    inner.flush().map_err(io)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_headers_encode_type_and_size_as_git_does() {
        assert_eq!(entry_header(Kind::Blob, 5), vec![0x35]);
        assert_eq!(entry_header(Kind::Commit, 16), vec![0x90, 0x01]);
        assert_eq!(entry_header(Kind::Tree, 0x1234), vec![0xa4, 0xa3, 0x02]);
    }
}
