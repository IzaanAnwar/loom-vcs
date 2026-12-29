//! Linux: every process of this user, through `/proc`: each thread's current directory, the root, each descriptor and
//! each file-backed mapping. A process is this user's when its effective user id is, read from its status, which the
//! kernel shows for every process; another user's processes are passed over, root's included, as a setuid program
//! such as `sudo` started by this user is. A process of this user that made itself non-dumpable has its other entries
//! owned by root and refused to this user, and that makes the view incomplete, as does anything else of this user's
//! that cannot be read, its status included. Descriptors parked in socket queues cannot be seen.

use std::path::{Path, PathBuf};

use super::Sighting;
use crate::lanes::backend::{HeldBy, Refusal};

/// Whether loom runs where processes are hidden from it rather than refused: never on Linux, where a process loom may
/// not inspect is refused, which the scan reads as an incomplete view.
pub(super) fn sandboxed() -> bool {
    false
}

/// What processes of this user hold under any of `roots`, and each one that could not be inspected in full.
pub(super) fn scan(roots: &[PathBuf]) -> (Vec<Sighting>, Vec<Refusal>) {
    let uid = unsafe { libc::getuid() };
    let mut sightings = vec![];
    let mut refused = vec![];
    let procs = match std::fs::read_dir("/proc") {
        Ok(procs) => procs,
        Err(e) => return (sightings, vec![Refusal { pid: 0, command: String::new(), why: format!("/proc: {e}") }]),
    };
    for entry in procs.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
        let dir = entry.path();
        let command = std::fs::read_to_string(dir.join("comm")).unwrap_or_default().trim().to_string();
        match is_users(&dir, uid) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(why) => {
                if !gone(&dir) {
                    refused.push(Refusal { pid, command, why });
                }
                continue;
            }
        }
        let (seen, why) = inspect(&dir, roots);
        if let Some(why) = why
            && !gone(&dir)
        {
            refused.push(Refusal { pid, command: command.clone(), why });
        }
        sightings.extend(seen.into_iter().map(|(how, path, writes)| Sighting {
            pid,
            command: command.clone(),
            how,
            path,
            writes,
        }));
    }
    (sightings, refused)
}

/// Whether the effective user id in `/proc/<pid>/status`, the second of its `Uid:` line, is `uid`; what failed when
/// the status cannot be read.
fn is_users(dir: &Path, uid: libc::uid_t) -> Result<bool, String> {
    let status = std::fs::read_to_string(dir.join("status")).map_err(|e| format!("status: {e}"))?;
    let ids = status.lines().find_map(|line| line.strip_prefix("Uid:")).ok_or("status: no Uid line")?;
    let effective = ids.split_whitespace().nth(1).and_then(|id| id.parse::<libc::uid_t>().ok());
    effective.map(|id| id == uid).ok_or_else(|| "status: no effective user id".to_string())
}

/// A process gone since the listing, or a zombie, has let go of everything it held.
fn gone(dir: &Path) -> bool {
    !dir.exists() || is_zombie(dir)
}

/// What one process holds under any of `roots`, and the first read the kernel refused, if any. A thread or a
/// descriptor gone between the listing and the read holds nothing.
fn inspect(dir: &Path, roots: &[PathBuf]) -> (Vec<(HeldBy, PathBuf, bool)>, Option<String>) {
    let mut seen = vec![];
    let mut refused = None;
    let mut add = |path: PathBuf, how, writes| {
        if roots.iter().any(|root| path.starts_with(root)) {
            seen.push((how, path, writes));
        }
    };
    let failed = |what: &str, e: std::io::Error| Some(format!("{what}: {e}"));
    let mut read = |link: &Path| match std::fs::read_link(link) {
        Ok(path) => Some(path),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound && refused.is_none() {
                refused = failed(&link.display().to_string(), e);
            }
            None
        }
    };
    let mut dirs = vec![dir.join("cwd"), dir.join("root")];
    match std::fs::read_dir(dir.join("task")) {
        Ok(tasks) => dirs.extend(tasks.flatten().map(|t| t.path().join("cwd"))),
        Err(e) => return (vec![], failed("task", e)),
    }
    let mut cwds = vec![];
    for link in dirs {
        cwds.extend(read(&link));
    }
    let fds = match std::fs::read_dir(dir.join("fd")) {
        Ok(fds) => fds,
        Err(e) => return (vec![], failed("fd", e)),
    };
    let mut descriptors = vec![];
    for fd in fds.flatten() {
        if let Some(path) = read(&fd.path()) {
            let info = std::fs::read_to_string(dir.join("fdinfo").join(fd.file_name())).unwrap_or_default();
            descriptors.push((path, opened_for_writing(&info)));
        }
    }
    let maps = match std::fs::read_to_string(dir.join("maps")) {
        Ok(maps) => maps,
        Err(e) => return (vec![], failed("maps", e)),
    };
    for path in cwds {
        add(path, HeldBy::CurrentDirectory, false);
    }
    for (path, writes) in descriptors {
        add(path, HeldBy::Descriptor, writes);
    }
    for (path, writes) in maps.lines().filter_map(mapping) {
        add(path, HeldBy::Mapping, writes);
    }
    (seen, refused)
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
    fn a_process_is_this_user_s_by_its_effective_user_id() {
        let scratch = tempfile::tempdir().unwrap();
        for (ids, users) in [
            ("1000\t1000\t1000\t1000", Some(true)),
            ("0\t1000\t0\t0", Some(true)),
            ("1000\t0\t0\t0", Some(false)),
            ("0\t0\t0\t0", Some(false)),
            ("1000", None),
        ] {
            std::fs::write(scratch.path().join("status"), format!("Name:\ta\nUid:\t{ids}\nGid:\t0\n")).unwrap();
            assert_eq!(is_users(scratch.path(), 1000).ok(), users, "{ids}");
        }
        std::fs::remove_file(scratch.path().join("status")).unwrap();
        let unread = is_users(scratch.path(), 1000).unwrap_err();
        assert!(unread.starts_with("status: "), "a status that cannot be read says so: {unread}");
    }

    /// The first process runs as root: this user's scan passes it over rather than reading it as refused.
    #[test]
    fn a_root_process_is_passed_over() {
        assert_ne!(unsafe { libc::getuid() }, 0, "the test runs as an ordinary user");
        assert_eq!(is_users(Path::new("/proc/1"), unsafe { libc::getuid() }), Ok(false));
    }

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
