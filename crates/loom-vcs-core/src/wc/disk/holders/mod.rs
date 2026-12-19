//! The processes seen holding a generation. Seeing one keeps the generation and is reported; seeing none proves
//! nothing, since another user's processes and descriptors in flight cannot be listed.
//!
//! The same scan names the files a process can write without moving their stamps: through a shared writable mapping,
//! or a descriptor opened for writing, which may have asked the kernel not to update the times. A save reads those
//! files whatever the stat record says.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
use self::linux as platform;
#[cfg(target_os = "macos")]
use self::macos as platform;
use crate::lanes::backend::{HeldBy, Holder, Holders};

/// One thing a process of this user holds: its current directory, a descriptor or a mapping, at a path as the kernel
/// reports it.
struct Sighting {
    pid: u32,
    command: String,
    how: HeldBy,
    path: PathBuf,
    /// The process can write the file through it.
    writes: bool,
}

/// What one look at every process of this user saw under some roots.
pub struct Scan {
    /// Each root as the kernel reports paths, with its links resolved.
    roots: Vec<PathBuf>,
    sightings: Vec<Sighting>,
    complete: bool,
}

impl Scan {
    /// Looks at every process of this user once, keeping what lies under any of `roots`.
    pub fn of(roots: &[PathBuf]) -> Scan {
        let roots: Vec<PathBuf> =
            roots.iter().map(|r| std::fs::canonicalize(r).unwrap_or_else(|_| r.clone())).collect();
        let (sightings, complete) = platform::scan(&roots);
        Scan { roots, sightings, complete }
    }

    /// The processes holding anything under `root`, one per process and way of holding.
    pub fn holders(&self, root: &Path) -> Holders {
        let mut seen: Vec<Holder> = vec![];
        for s in self.under(root) {
            if !seen.iter().any(|h| h.pid == s.pid && h.how == s.how) {
                seen.push(Holder { pid: s.pid, command: s.command.clone(), how: s.how });
            }
        }
        Holders { seen, complete: self.complete }
    }

    /// The paths under `root`, relative to it, of the files a process can write through a mapping or a descriptor.
    pub fn writable(&self, root: &Path) -> HashSet<String> {
        let Some(root) = self.resolved(root) else { return HashSet::new() };
        self.sightings
            .iter()
            .filter(|s| s.writes)
            .filter_map(|s| s.path.strip_prefix(root).ok())
            .filter_map(|rel| rel.to_str().map(str::to_string))
            .collect()
    }

    fn under(&self, root: &Path) -> impl Iterator<Item = &Sighting> {
        let root = self.resolved(root);
        self.sightings.iter().filter(move |s| root.is_some_and(|root| s.path.starts_with(root)))
    }

    /// `root` as the scan resolved it.
    fn resolved(&self, root: &Path) -> Option<&Path> {
        let wanted = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        self.roots.iter().find(|r| **r == wanted).map(PathBuf::as_path)
    }
}

/// Processes of this user whose current directory, descriptors or mappings lie under `root`.
pub fn holders_of(root: PathBuf) -> Holders {
    Scan::of(std::slice::from_ref(&root)).holders(&root)
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd as _;

    use super::*;

    /// A shared mapping of `file`, unmapped when dropped.
    struct Mapped(*mut libc::c_void);

    impl Mapped {
        fn of(file: &std::fs::File, prot: libc::c_int) -> Mapped {
            let at = unsafe { libc::mmap(std::ptr::null_mut(), 4, prot, libc::MAP_SHARED, file.as_raw_fd(), 0) };
            assert_ne!(at, libc::MAP_FAILED, "mmap: {}", std::io::Error::last_os_error());
            Mapped(at)
        }
    }

    impl Drop for Mapped {
        fn drop(&mut self) {
            unsafe { libc::munmap(self.0, 4) };
        }
    }

    #[test]
    fn a_scan_names_the_files_this_process_can_write_through_a_mapping_or_a_descriptor() {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("generation");
        std::fs::create_dir(&root).unwrap();
        for name in ["shared", "read", "written", "opened"] {
            std::fs::write(root.join(name), b"abcd").unwrap();
        }
        let open = |name: &str, write: bool| {
            std::fs::OpenOptions::new().read(true).write(write).open(root.join(name)).unwrap()
        };
        let _shared = Mapped::of(&open("shared", true), libc::PROT_READ | libc::PROT_WRITE);
        let _read = Mapped::of(&open("read", false), libc::PROT_READ);
        let _written = open("written", true);
        let _opened = open("opened", false);

        let scan = Scan::of(std::slice::from_ref(&root));
        let writable = scan.writable(&root);
        assert_eq!(writable, HashSet::from(["shared".to_string(), "written".to_string()]), "{writable:?}");
        let holders = scan.holders(&root).seen;
        for how in [HeldBy::Mapping, HeldBy::Descriptor] {
            assert!(holders.iter().any(|h| h.how == how && h.pid == std::process::id()), "{how:?}: {holders:?}");
        }
        assert_eq!(Scan::of(&[]).writable(&root), HashSet::new(), "a root the scan did not look under");
    }
}
