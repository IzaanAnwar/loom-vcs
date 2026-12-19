//! Linux: every process of this user, through `/proc`: each thread's current directory, the root, each descriptor and
//! each file-backed mapping. Another user's processes, and descriptors parked in socket queues, cannot be seen, which
//! is why this is a veto and never a proof.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::lanes::backend::{HeldBy, Holder};

/// Processes of this user holding anything under any of `roots`, and whether every process could be inspected.
pub fn scan(roots: &[PathBuf]) -> (Vec<Holder>, bool) {
    let uid = unsafe { libc::getuid() };
    let mut holders = vec![];
    let Ok(procs) = std::fs::read_dir("/proc") else { return (holders, false) };
    let mut complete = true;
    for entry in procs.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let dir = entry.path();
        if dir.metadata().map(|m| m.uid()).ok() != Some(uid) {
            complete = false;
            continue;
        }
        let command = std::fs::read_to_string(dir.join("comm")).unwrap_or_default().trim().to_string();
        let mut add = |path: PathBuf, how| {
            if roots.iter().any(|root| path.starts_with(root))
                && !holders.iter().any(|h: &Holder| h.pid == pid && h.how == how)
            {
                holders.push(Holder { pid, command: command.clone(), how });
            }
        };
        let mut dirs = vec![dir.join("cwd"), dir.join("root")];
        if let Ok(tasks) = std::fs::read_dir(dir.join("task")) {
            dirs.extend(tasks.flatten().map(|t| t.path().join("cwd")));
        }
        for link in dirs {
            if let Ok(path) = std::fs::read_link(link) {
                add(path, HeldBy::CurrentDirectory);
            }
        }
        if let Ok(fds) = std::fs::read_dir(dir.join("fd")) {
            for fd in fds.flatten() {
                if let Ok(path) = std::fs::read_link(fd.path()) {
                    add(path, HeldBy::Descriptor);
                }
            }
        }
        for path in mapping_paths(&dir) {
            add(path, HeldBy::Mapping);
        }
    }
    (holders, complete)
}

fn mapping_paths(dir: &Path) -> Vec<PathBuf> {
    let maps = std::fs::read_to_string(dir.join("maps")).unwrap_or_default();
    maps.lines().filter_map(mapped_path).collect()
}

/// The file a line of `/proc/<pid>/maps` maps: everything after the fifth field, which may hold spaces, with the
/// kernel's escape of a newline undone and its mark of a deleted file dropped. `None` for an anonymous mapping.
fn mapped_path(line: &str) -> Option<PathBuf> {
    let path = line.splitn(6, char::is_whitespace).nth(5)?.trim_start();
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    path.starts_with('/').then(|| PathBuf::from(path.replace("\\012", "\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mapped_path_is_read_whole_with_its_spaces() {
        let line = "7f00-7f10 rw-s 00000000 08:01 1234                       /home/u/My Projects/a b.txt";
        assert_eq!(mapped_path(line), Some(PathBuf::from("/home/u/My Projects/a b.txt")));
        let deleted = "7f00-7f10 r--s 00000000 08:01 1234   /tmp/x\\012y (deleted)";
        assert_eq!(mapped_path(deleted), Some(PathBuf::from("/tmp/x\ny")));
        assert_eq!(mapped_path("7f00-7f10 rw-p 00000000 00:00 0"), None);
        assert_eq!(mapped_path("7f00-7f10 rw-p 00000000 00:00 0                          [heap]"), None);
    }
}
