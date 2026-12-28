//! Linux: every process of this user, through `/proc`: each thread's current directory, the root, each descriptor and
//! each file-backed mapping. Another user's processes are passed over, and so are this user's privileged ones, which
//! the kernel does not let it inspect. Descriptors parked in socket queues cannot be seen.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::Sighting;
use crate::lanes::backend::HeldBy;

/// What processes of this user hold under any of `roots`, and whether every one of them could be inspected.
pub(super) fn scan(roots: &[PathBuf]) -> (Vec<Sighting>, bool) {
    let uid = unsafe { libc::getuid() };
    let mut sightings = vec![];
    let Ok(procs) = std::fs::read_dir("/proc") else { return (sightings, false) };
    let mut complete = true;
    for entry in procs.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let dir = entry.path();
        // A process gone since the listing holds nothing.
        let Ok(owner) = dir.metadata().map(|m| m.uid()) else { continue };
        if owner != uid {
            continue;
        }
        let command = std::fs::read_to_string(dir.join("comm")).unwrap_or_default().trim().to_string();
        let mut add = |path: PathBuf, how, writes| {
            if roots.iter().any(|root| path.starts_with(root)) {
                sightings.push(Sighting { pid, command: command.clone(), how, path, writes });
            }
        };
        let mut dirs = vec![dir.join("cwd"), dir.join("root")];
        if let Ok(tasks) = std::fs::read_dir(dir.join("task")) {
            dirs.extend(tasks.flatten().map(|t| t.path().join("cwd")));
        }
        for link in dirs {
            if let Ok(path) = std::fs::read_link(link) {
                add(path, HeldBy::CurrentDirectory, false);
            }
        }
        let fds = match std::fs::read_dir(dir.join("fd")) {
            Ok(fds) => fds,
            // The kernel lists the descriptors only of a process this user could trace. One it refuses changed its
            // credentials or holds capabilities this user lacks, so it is privileged and passed over like another
            // user's.
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => continue,
            // Any other failure makes the view incomplete, unless the process is gone or a zombie, which has let go of
            // everything it held.
            Err(_) => {
                complete &= !dir.exists() || is_zombie(&dir);
                continue;
            }
        };
        for fd in fds.flatten() {
            if let Ok(path) = std::fs::read_link(fd.path()) {
                let info = std::fs::read_to_string(dir.join("fdinfo").join(fd.file_name())).unwrap_or_default();
                add(path, HeldBy::Descriptor, opened_for_writing(&info));
            }
        }
        for (path, writes) in mappings(&dir) {
            add(path, HeldBy::Mapping, writes);
        }
    }
    (sightings, complete)
}

/// Whether `/proc/<pid>/stat` gives the process's state as a zombie. The state follows the command, which ends at the
/// last `)`.
fn is_zombie(dir: &Path) -> bool {
    let stat = std::fs::read_to_string(dir.join("stat")).unwrap_or_default();
    stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
}

/// Whether a descriptor's `/proc/<pid>/fdinfo` says it was opened for writing. Unreadable flags count as writing.
fn opened_for_writing(fdinfo: &str) -> bool {
    let flags = fdinfo.lines().find_map(|line| line.strip_prefix("flags:")).map(str::trim);
    flags.and_then(|f| i32::from_str_radix(f, 8).ok()).is_none_or(|f| f & libc::O_ACCMODE != libc::O_RDONLY)
}

fn mappings(dir: &Path) -> Vec<(PathBuf, bool)> {
    let maps = std::fs::read_to_string(dir.join("maps")).unwrap_or_default();
    maps.lines().filter_map(mapping).collect()
}

/// The file a line of `/proc/<pid>/maps` maps, and whether writes through it reach the file: shared and writable.
/// The path is everything after the fifth field, which may hold spaces, with the kernel's escape of a newline undone
/// and its mark of a deleted file dropped. `None` for an anonymous mapping.
fn mapping(line: &str) -> Option<(PathBuf, bool)> {
    let mut fields = line.splitn(6, char::is_whitespace);
    let perms = fields.nth(1)?.as_bytes();
    let path = fields.nth(3)?.trim_start();
    let path = path.strip_suffix(" (deleted)").unwrap_or(path);
    let writes = perms.get(1) == Some(&b'w') && perms.get(3) == Some(&b's');
    path.starts_with('/').then(|| (PathBuf::from(path.replace("\\012", "\n")), writes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zombie_is_told_by_the_state_after_the_last_parenthesis() {
        let scratch = tempfile::tempdir().unwrap();
        for (stat, zombie) in [("7 (a) Z) S 1", false), ("7 (a) S) Z 1", true), ("7 (Z) R 1", false), ("", false)] {
            std::fs::write(scratch.path().join("stat"), stat).unwrap();
            assert_eq!(is_zombie(scratch.path()), zombie, "{stat:?}");
        }
    }

    #[test]
    fn a_mapped_path_is_read_whole_with_its_spaces_and_writes_only_when_shared_and_writable() {
        let line = "7f00-7f10 rw-s 00000000 08:01 1234                       /home/u/My Projects/a b.txt";
        assert_eq!(mapping(line), Some((PathBuf::from("/home/u/My Projects/a b.txt"), true)));
        let deleted = "7f00-7f10 r--s 00000000 08:01 1234   /tmp/x\\012y (deleted)";
        assert_eq!(mapping(deleted), Some((PathBuf::from("/tmp/x\ny"), false)));
        let private = "7f00-7f10 rw-p 00000000 08:01 1234   /tmp/lib.so";
        assert_eq!(mapping(private), Some((PathBuf::from("/tmp/lib.so"), false)));
        assert_eq!(mapping("7f00-7f10 rw-p 00000000 00:00 0"), None);
        assert_eq!(mapping("7f00-7f10 rw-p 00000000 00:00 0                          [heap]"), None);
    }

    #[test]
    fn a_descriptor_writes_unless_its_flags_say_read_only() {
        assert!(!opened_for_writing("pos:\t0\nflags:\t0100000\nmnt_id:\t29\n"));
        assert!(opened_for_writing("pos:\t0\nflags:\t0100001\n"));
        assert!(opened_for_writing("pos:\t0\nflags:\t02100002\n"));
        assert!(opened_for_writing(""), "flags that cannot be read");
    }
}
