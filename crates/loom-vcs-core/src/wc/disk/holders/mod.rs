//! The processes seen holding a generation. Seeing one keeps the generation and is reported. The view is complete when
//! every process of this user was inspected: a retired generation lies in the area, which only this user may enter, so
//! another user's process holds one only if it entered it while it was at the copy's name, or if it is privileged. A
//! process of this user the kernel refuses to show, as it refuses one that made itself non-dumpable or a sandboxed one,
//! makes the view incomplete, and so does running where processes are hidden: a sandbox, a pid namespace of loom's
//! own, or a `/proc` that hides them. Descriptors in flight between processes are what a complete view can still miss.
//! Loom's own process is never a holder: what it has open under a generation, it opened to read or prune that
//! generation, and a program that embeds loom shares its process, so what that program holds is never seen here; the
//! lease that freeing takes on Linux sees it. Only macOS frees a file on this scan.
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
use crate::lanes::backend::{HeldBy, Holder, Holders, Refusal};

/// How many refusals a report names: one is enough to say why, a few show whether it is one process or many.
const REFUSALS_NAMED: usize = 8;

/// One thing a process of this user holds: its current directory, a descriptor, a fileport or a mapping, at a path as
/// the kernel reports it.
struct Sighting {
    pid: u32,
    command: String,
    how: HeldBy,
    path: PathBuf,
    /// The process can write the file through it.
    writes: bool,
    /// The device and inode number of what it holds, as the kernel reports them.
    #[cfg(target_os = "macos")]
    inode: (u64, u64),
}

/// What one look at every process of this user saw under some roots.
pub struct Scan {
    /// Each root as the kernel reports paths, with its links resolved.
    roots: Vec<PathBuf>,
    sightings: Vec<Sighting>,
    complete: bool,
    hidden: Option<String>,
    refused: Vec<Refusal>,
}

impl Scan {
    /// Looks at every other process of this user once, keeping what lies under any of `roots`.
    pub fn of(roots: &[PathBuf]) -> Scan {
        let roots = resolved(roots);
        #[cfg(target_os = "macos")]
        let found = platform::scan(&roots, &HashSet::new());
        #[cfg(target_os = "linux")]
        let found = platform::scan(&roots);
        Scan::of_found(roots, found)
    }

    /// As `of`, also keeping what is one of `inodes`, by device and inode number, wherever the kernel says it is: a
    /// file reached by another of its names is still that file.
    #[cfg(target_os = "macos")]
    pub fn of_files(roots: &[PathBuf], inodes: &HashSet<(u64, u64)>) -> Scan {
        let roots = resolved(roots);
        let inodes = inodes.iter().map(|&inode| platform::inode(inode)).collect();
        let found = platform::scan(&roots, &inodes);
        Scan::of_found(roots, found)
    }

    fn of_found(roots: Vec<PathBuf>, (mut sightings, mut refused): (Vec<Sighting>, Vec<Refusal>)) -> Scan {
        let own = platform::own_pid();
        sightings.retain(|s| s.pid != own);
        refused.retain(|r| r.pid != own);
        let hidden = platform::hidden();
        let complete = refused.is_empty() && hidden.is_none();
        refused.truncate(REFUSALS_NAMED);
        Scan { roots, sightings, complete, hidden, refused }
    }

    /// Whether a process holds the file named `name` under `root`, by that path or by its device and inode number.
    #[cfg(target_os = "macos")]
    pub fn holds(&self, root: &Path, name: &str, inode: (u64, u64)) -> bool {
        let path = self.resolved(root).map(|root| root.join(name));
        let inode = platform::inode(inode);
        self.sightings.iter().any(|s| s.inode == inode || path.as_ref().is_some_and(|path| s.path == *path))
    }

    /// The processes holding anything under `root`, one per process and way of holding.
    pub fn holders(&self, root: &Path) -> Holders {
        let mut seen: Vec<Holder> = vec![];
        for s in self.under(root) {
            if !seen.iter().any(|h| h.pid == s.pid && h.how == s.how) {
                seen.push(Holder { pid: s.pid, command: s.command.clone(), how: s.how });
            }
        }
        Holders { seen, complete: self.complete, hidden: self.hidden.clone(), refused: self.refused.clone() }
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

/// Each root with its links resolved, as the kernel reports paths.
fn resolved(roots: &[PathBuf]) -> Vec<PathBuf> {
    roots.iter().map(|r| std::fs::canonicalize(r).unwrap_or_else(|_| r.clone())).collect()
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

    /// Four files under a fresh root: `shared`, `read`, `written` and `opened`.
    fn generation() -> (tempfile::TempDir, PathBuf) {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("generation");
        std::fs::create_dir(&root).unwrap();
        for name in ["shared", "read", "written", "opened"] {
            std::fs::write(root.join(name), b"abcd").unwrap();
        }
        (scratch, root)
    }

    #[test]
    fn a_scan_never_counts_loom_s_own_mappings_and_descriptors() {
        let (_scratch, root) = generation();
        let open = |name: &str, write: bool| {
            std::fs::OpenOptions::new().read(true).write(write).open(root.join(name)).unwrap()
        };
        let _shared = Mapped::of(&open("shared", true), libc::PROT_READ | libc::PROT_WRITE);
        let _read = Mapped::of(&open("read", false), libc::PROT_READ);
        let _written = open("written", true);
        let _opened = open("opened", false);

        let scan = Scan::of(std::slice::from_ref(&root));
        assert_eq!(scan.writable(&root), HashSet::new());
        assert_eq!(scan.holders(&root).seen, vec![]);
    }

    #[test]
    fn a_scan_names_what_another_process_can_write_through_a_descriptor() {
        let (_scratch, root) = generation();
        let mut holder = std::process::Command::new("/bin/sh")
            .args(["-c", r#"exec 3>>"$1/written" 4<"$1/opened"; echo held; read line"#, "sh"])
            .arg(&root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(holder.stdout.as_mut().unwrap()), &mut said).unwrap();
        assert_eq!(said, "held\n");

        let scan = Scan::of(std::slice::from_ref(&root));
        let writable = scan.writable(&root);
        let holders = scan.holders(&root).seen;
        drop(holder.stdin.take());
        holder.wait().unwrap();
        assert_eq!(writable, HashSet::from(["written".to_string()]), "{writable:?}");
        assert!(holders.iter().any(|h| h.how == HeldBy::Descriptor && h.pid == holder.id()), "{holders:?}");
        assert_eq!(Scan::of(&[]).writable(&root), HashSet::new(), "a root the scan did not look under");
    }

    /// A process of this user that made itself non-dumpable, so the kernel shows its descriptors to nobody but root.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_of_this_user_the_kernel_will_not_show_makes_the_view_incomplete() {
        let mut ready = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(ready.as_mut_ptr()) }, 0);
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
        if pid == 0 {
            // Only calls that are safe after a fork in a threaded process.
            unsafe {
                libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                libc::write(ready[1], b"r".as_ptr().cast(), 1);
                loop {
                    libc::pause();
                }
            }
        }
        let mut byte = [0u8; 1];
        assert_eq!(unsafe { libc::read(ready[0], byte.as_mut_ptr().cast(), 1) }, 1);
        let root = std::env::temp_dir();
        let holders = Scan::of(std::slice::from_ref(&root)).holders(&root);
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
            libc::close(ready[0]);
            libc::close(ready[1]);
        }
        assert!(!holders.complete, "a hidden process of this user was read as holding nothing");
        assert!(!holders.refused.is_empty(), "the view says which process it could not read");
    }
}
