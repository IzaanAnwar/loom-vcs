//! [`Contents`] read from a store's own git repository, where every commit of a store on jj's git backend is a git
//! commit. Only the hardened git runs, and only on the store's repository.

use std::path::PathBuf;

use super::{Contents, FileChange};
use crate::git_cmd;
use crate::host::github::commit_from_hex;
use crate::lanes::ids::{CommitId, hex};
use crate::rule::{Failure, Rule};

/// A submodule's mode.
const GITLINK: &str = "160000";

pub struct GitContents {
    git_dir: PathBuf,
}

impl GitContents {
    pub fn new(git_dir: impl Into<PathBuf>) -> Self {
        Self { git_dir: git_dir.into() }
    }

    fn git(&self, args: &[&str]) -> Result<Vec<u8>, Failure> {
        git_cmd::run(&self.git_dir, args).map(|out| out.stdout).map_err(read_failure)
    }

    fn tree(&self, commit: &str) -> Result<String, Failure> {
        let out = self.git(&["rev-parse", "--verify", &format!("{commit}^{{tree}}")])?;
        Ok(String::from_utf8_lossy(&out).trim().to_string())
    }

    /// The bytes of each blob, in order, read in one pass.
    fn blobs(&self, ids: &[&str]) -> Result<Vec<Vec<u8>>, Failure> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
        let out = git_cmd::run_with_input(&self.git_dir, ["cat-file", "--batch"], input.as_bytes())
            .map_err(read_failure)?
            .stdout;
        let (mut blobs, mut rest) = (vec![], out.as_slice());
        for id in ids {
            let bad = || Failure::new(Rule::Bug, format!("git did not give the bytes of blob {id}"));
            let end = rest.iter().position(|b| *b == b'\n').ok_or_else(bad)?;
            let header = String::from_utf8_lossy(&rest[..end]);
            let size: usize = header.rsplit(' ').next().and_then(|s| s.parse().ok()).ok_or_else(bad)?;
            let body = rest.get(end + 1..end + 1 + size).ok_or_else(bad)?;
            blobs.push(body.to_vec());
            rest = rest.get(end + 2 + size..).unwrap_or_default();
        }
        Ok(blobs)
    }
}

/// One side of a file in a diff.
enum Side {
    Absent,
    /// A submodule: its entry names a commit of another repository, whose bytes are not here.
    Gitlink,
    Blob(String),
}

impl Side {
    fn of(mode: &str, id: &str) -> Self {
        match (mode, id) {
            // git writes an id of all zeros for the side a file is missing from.
            (_, id) if id.bytes().all(|b| b == b'0') => Side::Absent,
            (GITLINK, _) => Side::Gitlink,
            (_, id) => Side::Blob(id.to_string()),
        }
    }
}

fn read_failure(error: crate::Error) -> Failure {
    Failure::new(Rule::Bug, format!("reading the store's commits: {error}"))
}

impl Contents for GitContents {
    fn own_diff(&self, commit: &CommitId) -> Result<Vec<FileChange>, Failure> {
        let (parent, commit) = (hex(self.parent(commit)?.as_bytes()), hex(commit.as_bytes()));
        let out = self.git(&["diff-tree", "-r", "-z", "--no-renames", "--no-commit-id", &parent, &commit])?;
        let mut fields = out.split(|b| *b == 0).filter(|field| !field.is_empty());
        let mut entries = vec![];
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let meta = String::from_utf8_lossy(meta);
            let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [old_mode, new_mode, old_id, new_id, ..] = parts.as_slice() else {
                return Err(Failure::new(Rule::Bug, format!("git's diff line {meta:?} is not one it writes")));
            };
            let path = String::from_utf8_lossy(path).into_owned();
            entries.push((path, Side::of(old_mode, old_id), Side::of(new_mode, new_id)));
        }
        let wanted: Vec<&str> = entries
            .iter()
            .flat_map(|(_, before, after)| [before, after])
            .filter_map(|side| match side {
                Side::Blob(id) => Some(id.as_str()),
                Side::Absent | Side::Gitlink => None,
            })
            .collect();
        let mut blobs = self.blobs(&wanted)?.into_iter();
        let mut bytes = |side: &Side| match side {
            Side::Absent => None,
            Side::Gitlink => Some(vec![]),
            Side::Blob(_) => blobs.next(),
        };
        let mut changes = vec![];
        for (path, before, after) in &entries {
            let before = bytes(before);
            changes.push(FileChange { path: path.clone(), before, after: bytes(after) });
        }
        Ok(changes)
    }

    fn parent(&self, commit: &CommitId) -> Result<CommitId, Failure> {
        let out = self.git(&["rev-parse", "--verify", &format!("{}^1", hex(commit.as_bytes()))])?;
        let parent = String::from_utf8_lossy(&out);
        commit_from_hex(parent.trim()).ok_or_else(|| Failure::new(Rule::Bug, "git named a parent that is not a commit"))
    }

    fn description(&self, commit: &CommitId) -> Result<String, Failure> {
        let out = self.git(&["cat-file", "commit", &hex(commit.as_bytes())])?;
        let at = out.windows(2).position(|w| w == b"\n\n").map_or(out.len(), |at| at + 2);
        Ok(String::from_utf8_lossy(&out[at..]).into_owned())
    }

    fn same_patch(&self, sent: &CommitId, current: &CommitId) -> Result<bool, Failure> {
        let (sent_parent, current_parent) = (self.parent(sent)?, self.parent(current)?);
        let (sent, current) = (hex(sent.as_bytes()), hex(current.as_bytes()));
        let wanted = self.tree(&current)?;
        if sent_parent == current_parent {
            return Ok(self.tree(&sent)? == wanted);
        }
        let base = format!("--merge-base={}", hex(sent_parent.as_bytes()));
        let onto = hex(current_parent.as_bytes());
        let out =
            git_cmd::attempt(&self.git_dir, ["merge-tree", "--write-tree", "--no-messages", &base, &onto, &sent], b"")
                .map_err(read_failure)?;
        let moved = String::from_utf8_lossy(&out.stdout);
        // A patch that no longer applies cleanly is not the one sent, whatever the change holds now.
        Ok(out.status.success() && moved.lines().next() == Some(wanted.as_str()))
    }

    fn has_dir(&self, commit: &CommitId, dir: &str) -> Result<bool, Failure> {
        if dir.is_empty() {
            return Ok(true);
        }
        let spec = format!("{}:{dir}", hex(commit.as_bytes()));
        let out = git_cmd::attempt(&self.git_dir, ["cat-file", "-t", &spec], b"").map_err(read_failure)?;
        Ok(out.status.success() && out.stdout.trim_ascii() == b"tree")
    }
}
