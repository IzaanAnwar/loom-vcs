//! A conflicted path as a file a person or an agent edits: its sides between markers when a copy is built, parsed back
//! into the conflict when the copy is read.
//!
//! Two sides use git's style, which editors and merge tools know; three or more use jj's snapshot style, which git's
//! cannot express. A read parses only paths the tree it edits holds conflicted, so marker text in any other file is
//! content.

use jj_lib::backend::{CopyId as JjCopyId, MergedTreeValue, MergedTreeValueExt as _, TreeValue};
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::conflicts::{
    self, ConflictMarkerStyle, ConflictMaterializeOptions, choose_materialized_conflict_marker_len,
    materialize_merge_result_to_bytes,
};
use jj_lib::merge::Merge;
use jj_lib::repo_path::RepoPath;
use jj_lib::store::Store;

use crate::engine::store_git::block_on;
use crate::error::{EngineContext as _, Result};

/// A conflicted path as the file a copy holds.
pub(super) struct Materialized {
    pub(super) bytes: Vec<u8>,
    pub(super) executable: bool,
    /// The marker length the file was written with, and is parsed with.
    pub(super) marker_len: usize,
}

/// The characters a marker line repeats, as jj parses them.
const MARKER_CHARS: &[u8] = b"<>+-%\\|=";

/// The file a copy holds for a conflicted path.
pub(super) fn materialize(store: &Store, path: &RepoPath, value: &MergedTreeValue) -> Result<Materialized> {
    let labels = ConflictLabels::unlabeled();
    let file = block_on(conflicts::try_materialize_file_conflict_value(store, path, value, &labels))
        .ctx("reading a conflict's sides")?;
    let Some(file) = file else {
        // A file against a directory, a link or a pinned commit has no text to merge: the copy says what is there.
        let bytes = format!("conflict: {} sides that are not all files\n", value.num_sides()).into_bytes();
        return Ok(Materialized { bytes, executable: false, marker_len: 0 });
    };
    let marker_style =
        if file.contents.num_sides() == 2 { ConflictMarkerStyle::Git } else { ConflictMarkerStyle::Snapshot };
    let marker_len = choose_materialized_conflict_marker_len(&file.contents);
    let options =
        ConflictMaterializeOptions { marker_style, marker_len: Some(marker_len), merge: store.merge_options().clone() };
    let bytes = materialize_merge_result_to_bytes(&file.contents, &file.labels, &options).into();
    Ok(Materialized { bytes, executable: file.executable.unwrap_or(false), marker_len })
}

/// What a conflicted path becomes once its file reads `bytes`: the same conflict when the file is unchanged, the
/// conflict with its sides updated when the markers still parse, otherwise the bytes as a resolved file.
pub(super) fn parse(
    store: &Store,
    path: &RepoPath,
    conflict: &MergedTreeValue,
    bytes: &[u8],
    executable: bool,
) -> Result<MergedTreeValue> {
    let written = materialize(store, path, conflict)?;
    if written.bytes == bytes {
        return Ok(conflict.clone());
    }
    let file = |id| TreeValue::File { id, executable, copy_id: JjCopyId::placeholder() };
    let Some(ids) = conflict.to_file_id_merge().filter(|_| written.marker_len > 0) else {
        let id = block_on(store.write_file(path, &mut &bytes[..])).ctx("writing a file")?;
        return Ok(Merge::normal(file(id)));
    };
    let updated = block_on(conflicts::update_from_content(&ids, store, path, bytes, written.marker_len))
        .ctx("reading a conflict's markers")?;
    Ok(updated.map(|id| id.clone().map(file)))
}

/// Whether `bytes` hold a line that reads as a conflict marker at least `len` long.
pub(super) fn has_marker_lines(bytes: &[u8], len: usize) -> bool {
    bytes.split(|&b| b == b'\n').any(|line| {
        let Some(&first) = line.first().filter(|first| MARKER_CHARS.contains(first)) else { return false };
        let run = line.iter().take_while(|&&b| b == first).count();
        run >= len && line.get(run).is_none_or(|next| next.is_ascii_whitespace())
    })
}

#[cfg(test)]
mod tests {
    use super::has_marker_lines;

    #[test]
    fn a_marker_line_is_a_run_of_one_marker_character_ending_the_line_or_a_word() {
        assert!(has_marker_lines(b"a\n<<<<<<< ours\nb\n", 7));
        assert!(has_marker_lines(b"Title\n=======\n", 7), "a setext underline reads as a separator");
        assert!(!has_marker_lines(b"======\n", 7), "shorter than the conflict's markers");
        assert!(!has_marker_lines(b"<<<<<<<<x\n", 7), "a run must end the line or a word");
        assert!(!has_marker_lines(b"a <<<<<<< b\n", 7), "only at the start of a line");
    }
}
