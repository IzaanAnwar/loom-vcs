//! Files a power cut damaged in a store of format 1, where a name could outlive its content. One empty object or ref
//! stops git from importing, packing and checking, so they are set aside once, when such a store is first opened.

use std::path::{Path, PathBuf};

use gix::odb::loose;
use jj_lib::object_id::ObjectId as _;

use super::keep::KEEP_PREFIX;
use super::{GitStore, set_aside as set_file_aside};
use crate::error::{EngineContext as _, Error, Result};
use crate::git_cmd;

/// Sets aside every loose object that does not hold what its name says, and every ref that does not lead to a whole
/// history and that no published operation needs. What an operation needs stays, for `fsck` to report.
pub(super) fn set_aside(store: &GitStore) -> Result<()> {
    let objects = store.git_dir.join("objects");
    let loose = loose::Store::at(&objects, gix::hash::Kind::Sha1);
    let mut buf = vec![];
    for id in loose.iter() {
        let id = id.ctx("listing the store's objects")?;
        let whole = match loose.try_find(&id, &mut buf) {
            Ok(Some(object)) => {
                gix::objs::compute_hash(gix::hash::Kind::Sha1, object.kind, object.data).is_ok_and(|hash| hash == id)
            }
            _ => false,
        };
        if !whole {
            let hex = id.to_hex().to_string();
            set_file_aside(&store.root, &objects.join(&hex[..2]).join(&hex[2..]), "objects")?;
        }
    }
    store.durability.flush_object_names()?;
    let published: String = store.published_commits()?.iter().map(|id| format!("^{}\n", id.hex())).collect();
    let whole = |ids: &str| {
        let args = ["rev-list", "--objects", "--quiet", "--stdin"];
        git_cmd::run_with_input(&store.git_dir, args, format!("{ids}{published}").as_bytes()).is_ok()
    };
    let mut refs = vec![];
    loose_refs(&store.git_dir.join("refs"), &mut refs)?;
    let id_in = |path: &PathBuf| std::fs::read_to_string(path).ok().map(|text| text.trim().to_string());
    let ids: Vec<_> = refs.iter().map(|path| id_in(path).filter(|id| id.len() == 40)).collect();
    // One look at all of them, as almost always nothing is wrong.
    if ids.iter().all(Option::is_some) && whole(&ids.iter().flatten().map(|id| format!("{id}\n")).collect::<String>()) {
        return Ok(());
    }
    for (path, id) in refs.iter().zip(&ids) {
        if id.as_ref().is_some_and(|id| whole(&format!("{id}\n"))) {
            continue;
        }
        set_file_aside(&store.root, path, "refs")?;
        // A keep ref is named after its commit, so what it held is known.
        let commit = path.strip_prefix(store.git_dir.join(KEEP_PREFIX)).ok().and_then(Path::to_str);
        if let Some(commit) = commit.filter(|commit| whole(&format!("{commit}\n"))) {
            git_cmd::run(&store.git_dir, ["update-ref", &format!("{KEEP_PREFIX}{commit}"), commit])?;
        }
    }
    Ok(())
}

fn loose_refs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).map_err(Error::io(dir.display()))? {
        let entry = entry.map_err(Error::io(dir.display()))?;
        if entry.file_type().map_err(Error::io(entry.path().display()))?.is_dir() {
            loose_refs(&entry.path(), out)?;
        } else if entry.path().extension().is_none_or(|e| e != "lock") {
            out.push(entry.path());
        }
    }
    Ok(())
}
