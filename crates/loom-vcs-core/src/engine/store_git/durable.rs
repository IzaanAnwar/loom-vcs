//! Making writes survive a crash or a power cut.

use std::fs::File;
use std::path::Path;

use crate::error::{Error, Result};
use crate::fault::kill_point;

/// Flushes a directory's entries, so files created or removed in it stay created or removed.
pub(crate) fn sync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path).and_then(|dir| dir.sync_all()).map_err(Error::io(path.display()))?;
    let _ = path;
    Ok(())
}

/// Writes a file so that, after a crash or power cut, it holds either its old content or all of the new one.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let dir = path.parent().ok_or_else(|| Error::Refused(format!("{} has no directory", path.display())))?;
    let tmp = dir.join(format!(".{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
    let mut file = File::create(&tmp).map_err(Error::io(tmp.display()))?;
    file.write_all(bytes).and_then(|()| file.sync_all()).map_err(Error::io(tmp.display()))?;
    drop(file);
    kill_point("write_atomic.rename.before");
    std::fs::rename(&tmp, path).map_err(Error::io(path.display()))?;
    sync_dir(dir)
}

/// Flushes every file and directory under `root`.
pub(crate) fn sync_tree(root: &Path) -> Result<()> {
    for entry in std::fs::read_dir(root).map_err(Error::io(root.display()))? {
        let entry = entry.map_err(Error::io(root.display()))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(Error::io(path.display()))?;
        if kind.is_dir() {
            sync_tree(&path)?;
        } else if kind.is_file() {
            sync_file(&path)?;
        }
    }
    sync_dir(root)
}

/// Flushes one file's contents. Windows flushes only through a handle opened for writing.
fn sync_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    let file = File::open(path);
    #[cfg(not(unix))]
    let file = File::options().write(true).open(path);
    file.and_then(|file| file.sync_all()).map_err(Error::io(path.display()))
}
