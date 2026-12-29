//! macOS: every process of this user, through `proc_pidinfo`: its current and root directories, each descriptor's
//! vnode, each Mach fileport's, and each file-backed mapping, by path and by device and inode number. A process runs
//! as this user when its effective user id is this user's; another user's processes are passed over, root's included,
//! as a setuid program such as `sudo` started by this user is: the area's mode keeps other users out, and root is
//! beyond what a scan without leases can answer for. A descriptor in flight in an `SCM_RIGHTS` message cannot be
//! listed.

use std::collections::HashSet;
use std::ffi::{CStr, c_void};
use std::mem::size_of;
use std::path::{Path, PathBuf};

use super::super::sys;
use super::Sighting;
use crate::lanes::backend::{HeldBy, Refusal};

const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
/// `PROC_PIDLISTFILEPORTS`: the Mach fileports a process holds, each an open file with no descriptor.
const PROC_PIDLISTFILEPORTS: libc::c_int = 14;
/// `PROC_PIDFILEPORTVNODEPATHINFO`: a fileport's vnode, as `PROC_PIDFDVNODEPATHINFO` gives a descriptor's.
const PROC_PIDFILEPORTVNODEPATHINFO: libc::c_int = 2;
/// `PROC_PIDREGIONPATHINFO2`: the next region backed by a vnode, at or after an address.
const PROC_PIDREGIONPATHINFO2: libc::c_int = 22;
/// A process with more descriptors than this is listed up to it.
const MAX_FDS: usize = 1 << 16;
/// `FWRITE` from `<sys/fcntl.h>`: a descriptor opened for writing.
const FWRITE: u32 = 0x0002;
/// `VM_PROT_WRITE` from `<mach/vm_prot.h>`.
const VM_PROT_WRITE: u32 = 0x02;
/// `SM_COW` from `<mach/vm_region.h>`: a private mapping no write has touched, whose writes never reach its file.
const SM_COW: u32 = 1;
/// Where `pri_share_mode` sits among `proc_regioninfo`'s counts.
const SHARE_MODE: usize = 9;

/// `struct proc_fileinfo` from `<sys/proc_info.h>`.
#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

/// `struct proc_fileportinfo`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcFileportInfo {
    proc_fileport: u32,
    proc_fdtype: u32,
}

/// `struct vnode_fdinfowithpath`.
#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

/// `struct proc_regioninfo`.
#[repr(C)]
struct ProcRegionInfo {
    pri_protection: u32,
    pri_max_protection: u32,
    pri_inheritance: u32,
    pri_flags: u32,
    pri_offset: u64,
    pri_counts: [u32; 14],
    pri_address: u64,
    pri_size: u64,
}

/// `struct proc_regionwithpathinfo`.
#[repr(C)]
struct ProcRegionWithPathInfo {
    prp_prinfo: ProcRegionInfo,
    prp_vip: libc::vnode_info_path,
}

/// `PROC_UID_ONLY` from `<sys/proc_info.h>`: the processes whose effective user id is the one given.
const PROC_UID_ONLY: u32 = 4;
/// `SANDBOX_FILTER_NONE` from `<sandbox.h>`.
const SANDBOX_FILTER_NONE: libc::c_int = 0;

unsafe extern "C" {
    fn sandbox_check(pid: libc::pid_t, operation: *const libc::c_char, filter: libc::c_int, ...) -> libc::c_int;
    fn proc_pidfileportinfo(
        pid: libc::c_int,
        fileport: u32,
        flavor: libc::c_int,
        buffer: *mut c_void,
        size: libc::c_int,
    ) -> libc::c_int;
}

/// Why loom cannot see every process of this user, if it cannot: it runs in a sandbox, which hides them.
pub(super) fn hidden() -> Option<String> {
    let sandboxed = unsafe { sandbox_check(libc::getpid(), std::ptr::null(), SANDBOX_FILTER_NONE) == 1 };
    sandboxed.then(|| "loom runs in a macOS sandbox".to_string())
}

pub(super) fn own_pid() -> u32 {
    std::process::id()
}

/// A device and inode number as both `stat` and `proc_pidinfo` give them: the device is 32 bits, which a widening
/// may have signed.
pub(super) fn inode((dev, ino): (u64, u64)) -> (u64, u64) {
    (dev & 0xFFFF_FFFF, ino)
}

/// The kernel refused a read for a reason but the process being gone: what was read, and the error.
struct Refused {
    why: String,
    errno: Option<i32>,
}

/// The outcome of the call that just failed: `Ok(None)` when the process is gone, else what it refused.
fn failed<T>(what: impl std::fmt::Display) -> Result<Option<T>, Refused> {
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => Ok(None),
        errno => Err(Refused { why: format!("{what}: {err}"), errno }),
    }
}

/// A file a process holds: its path, whether the process can write it through what holds it, and its device and inode
/// number.
type Held = (PathBuf, bool, (u64, u64));

/// What one process holds under any of `roots` or among `inodes`, each with its command, and the first read refused,
/// if any.
type Seen = (Vec<(String, HeldBy, Held)>, Option<String>);

/// What processes of this user hold under any of `roots` or among `inodes`, and each one that could not be inspected
/// in full.
pub(super) fn scan(roots: &[PathBuf], inodes: &HashSet<(u64, u64)>) -> (Vec<Sighting>, Vec<Refusal>) {
    let uid = unsafe { libc::geteuid() };
    let mut sightings = vec![];
    let (pids, mut refused) = users_pids(uid);
    for pid in pids {
        let (seen, why) = match inspect(pid, roots, inodes) {
            Ok(Some(found)) => found,
            Ok(None) => continue,
            Err(Refused { why, .. }) => (vec![], Some(why)),
        };
        // The kernel refuses another user's process; one listed as this user's may have run a setuid program since.
        if let Some(why) = why.filter(|_| leaves_view_incomplete(effective_uid(pid), uid)) {
            refused.push(Refusal { pid: pid as u32, command: name_of(pid), why });
        }
        sightings.extend(seen.into_iter().map(|(command, how, (path, writes, inode))| Sighting {
            pid: pid as u32,
            command,
            how,
            path,
            writes,
            inode,
        }));
    }
    (sightings, refused)
}

/// A process's name, for a person reading why the view is incomplete; empty when the kernel gives none.
fn name_of(pid: libc::c_int) -> String {
    let mut name = [0u8; 256];
    let got = unsafe { libc::proc_name(pid, name.as_mut_ptr().cast(), name.len() as u32) };
    String::from_utf8_lossy(&name[..got.max(0) as usize]).into_owned()
}

/// Every process whose effective user id is `uid`, and the listing if the kernel refused it.
fn users_pids(uid: libc::uid_t) -> (Vec<libc::c_int>, Vec<Refusal>) {
    match listed(uid) {
        Ok(pids) => (pids, vec![]),
        Err(why) => (vec![], vec![Refusal { pid: 0, command: String::new(), why }]),
    }
}

/// The processes `proc_listpids` names as running with the effective user id `uid`.
fn listed(uid: libc::uid_t) -> Result<Vec<libc::c_int>, String> {
    let refused = || format!("proc_listpids: {}", std::io::Error::last_os_error());
    let count = unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0) };
    if count < 0 {
        return Err(refused());
    }
    let mut pids = vec![0 as libc::c_int; count as usize / size_of::<libc::c_int>() + 64];
    let bytes = (pids.len() * size_of::<libc::c_int>()) as libc::c_int;
    let got = unsafe { libc::proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), bytes) };
    if got < 0 {
        return Err(refused());
    }
    pids.truncate(got as usize / size_of::<libc::c_int>());
    pids.retain(|pid| *pid > 0);
    Ok(pids)
}

/// A process's effective user id: `pbsi_uid` is the effective one, and xnu exempts `PROC_PIDT_SHORTBSDINFO` from the
/// same-user check the other flavours make. `Ok(None)` when the process is gone.
fn effective_uid(pid: libc::c_int) -> Result<Option<libc::uid_t>, Refused> {
    Ok(info::<libc::proc_bsdshortinfo>(pid, libc::PROC_PIDT_SHORTBSDINFO, 0)?.map(|short| short.pbsi_uid))
}

/// Whether a refused process leaves the view incomplete: it does while it runs as `uid` or its user id cannot be read,
/// and not once it is gone or runs as another user.
fn leaves_view_incomplete(euid: Result<Option<libc::uid_t>, Refused>, uid: libc::uid_t) -> bool {
    match euid {
        Ok(Some(euid)) => euid == uid,
        Ok(None) => false,
        Err(_) => true,
    }
}

/// What one process holds under any of `roots` or among `inodes`; `Ok(None)` for a process gone or a zombie, which has
/// let go of everything it held.
fn inspect(pid: libc::c_int, roots: &[PathBuf], inodes: &HashSet<(u64, u64)>) -> Result<Option<Seen>, Refused> {
    let Some(bsd) = info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO, 0)? else { return Ok(None) };
    if bsd.pbi_status == libc::SZOMB {
        return Ok(None);
    }
    let command = text(&bsd.pbi_name).filter(|n| !n.is_empty()).or_else(|| text(&bsd.pbi_comm)).unwrap_or_default();
    let Some(dirs) = info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO, 0)? else { return Ok(None) };
    let Some((descriptors, fd_refused)) = descriptors(pid)? else { return Ok(None) };
    let (fileports, port_refused) = fileports(pid);
    let (mappings, map_refused) = mappings(pid);
    let mut seen = vec![];
    let mut add = |how, held: Held| {
        if roots.iter().any(|root| held.0.starts_with(root)) || inodes.contains(&held.2) {
            seen.push((command.clone(), how, held));
        }
    };
    for dir in [&dirs.pvi_cdir, &dirs.pvi_rdir] {
        add(HeldBy::CurrentDirectory, (vnode_path(dir), false, vnode_inode(dir)));
    }
    for held in descriptors.into_iter().chain(fileports) {
        add(HeldBy::Descriptor, held);
    }
    for held in mappings {
        add(HeldBy::Mapping, held);
    }
    Ok(Some((seen, fd_refused.or(port_refused).or(map_refused))))
}

/// One fixed-size `proc_pidinfo` answer; `Ok(None)` when the process is gone.
fn info<T>(pid: libc::c_int, flavor: libc::c_int, arg: u64) -> Result<Option<T>, Refused> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let size = size_of::<T>() as libc::c_int;
    sys::clear_errno();
    let got = unsafe { libc::proc_pidinfo(pid, flavor, arg, value.as_mut_ptr().cast::<c_void>(), size) };
    if got == size {
        return Ok(Some(unsafe { value.assume_init() }));
    }
    failed(format_args!("proc_pidinfo {flavor}"))
}

/// Each descriptor's file and whether it was opened for writing, and the first descriptor the kernel would not
/// describe; `Ok(None)` when the process is gone.
#[allow(clippy::type_complexity)]
fn descriptors(pid: libc::c_int) -> Result<Option<(Vec<Held>, Option<String>)>, Refused> {
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 256];
    loop {
        let bytes = (fds.len() * size_of::<libc::proc_fdinfo>()) as libc::c_int;
        sys::clear_errno();
        let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
        // No descriptors at all is an answer of no bytes and no error.
        if got <= 0 && std::io::Error::last_os_error().raw_os_error() != Some(0) {
            return failed("proc_pidinfo PROC_PIDLISTFDS");
        }
        let listed = got.max(0) as usize / size_of::<libc::proc_fdinfo>();
        if listed < fds.len() || fds.len() >= MAX_FDS {
            fds.truncate(listed);
            break;
        }
        fds.resize(fds.len() * 4, libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 });
    }
    let mut paths = vec![];
    let mut refused = None;
    for fd in fds.iter().filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32) {
        let mut value = std::mem::MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
        let size = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
        let got =
            unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, value.as_mut_ptr().cast(), size) };
        if got == size {
            let info = unsafe { value.assume_init() };
            paths.push((vnode_path(&info.pvip), info.pfi.fi_openflags & FWRITE != 0, vnode_inode(&info.pvip)));
        } else {
            // A descriptor closed since the listing, or a process gone since, held nothing.
            let err = std::io::Error::last_os_error();
            if !matches!(err.raw_os_error(), Some(libc::EBADF | libc::ESRCH)) && refused.is_none() {
                refused = Some(format!("proc_pidfdinfo {}: {err}", fd.proc_fd));
            }
        }
    }
    Ok(Some((paths, refused)))
}

/// Each fileport's file and whether it was opened for writing, and the first fileport the kernel would not describe.
/// A process gone since its listing holds none.
fn fileports(pid: libc::c_int) -> (Vec<Held>, Option<String>) {
    let empty = ProcFileportInfo { proc_fileport: 0, proc_fdtype: 0 };
    let mut ports = vec![empty; 64];
    loop {
        let bytes = (ports.len() * size_of::<ProcFileportInfo>()) as libc::c_int;
        sys::clear_errno();
        let got = unsafe { libc::proc_pidinfo(pid, PROC_PIDLISTFILEPORTS, 0, ports.as_mut_ptr().cast(), bytes) };
        let err = std::io::Error::last_os_error();
        if got <= 0 && err.raw_os_error() != Some(0) {
            return match err.raw_os_error() {
                Some(libc::ESRCH) => (vec![], None),
                _ => (vec![], Some(format!("proc_pidinfo PROC_PIDLISTFILEPORTS: {err}"))),
            };
        }
        let listed = got.max(0) as usize / size_of::<ProcFileportInfo>();
        if listed < ports.len() || ports.len() >= MAX_FDS {
            ports.truncate(listed);
            break;
        }
        ports.resize(ports.len() * 4, empty);
    }
    let mut held = vec![];
    let mut refused = None;
    for port in ports.iter().filter(|port| port.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32) {
        let mut value = std::mem::MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
        let size = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
        let flavor = PROC_PIDFILEPORTVNODEPATHINFO;
        let got = unsafe { proc_pidfileportinfo(pid, port.proc_fileport, flavor, value.as_mut_ptr().cast(), size) };
        if got == size {
            let info = unsafe { value.assume_init() };
            held.push((vnode_path(&info.pvip), info.pfi.fi_openflags & FWRITE != 0, vnode_inode(&info.pvip)));
        } else {
            let err = std::io::Error::last_os_error();
            if !matches!(err.raw_os_error(), Some(libc::EBADF | libc::ESRCH | libc::ENOENT)) && refused.is_none() {
                refused = Some(format!("proc_pidfileportinfo {}: {err}", port.proc_fileport));
            }
        }
    }
    (held, refused)
}

/// Each file-backed region's file, and whether writes through it can reach the file: it may be made writable, and it is
/// not a private copy no write has touched. A shared region's share mode varies with how many processes map it, so
/// every mode but `SM_COW` counts as writing: reading a file again costs only the read.
/// The walk ends where the kernel finds no region at or after the address, which it answers with no bytes and no
/// error, or `EINVAL`; any other failure is a refusal.
fn mappings(pid: libc::c_int) -> (Vec<Held>, Option<String>) {
    let mut paths = vec![];
    let mut address = 0u64;
    loop {
        let region = match info::<ProcRegionWithPathInfo>(pid, PROC_PIDREGIONPATHINFO2, address) {
            Ok(Some(region)) => region,
            Ok(None) => return (paths, None),
            Err(Refused { errno: Some(0 | libc::EINVAL), .. }) => return (paths, None),
            Err(Refused { why, .. }) => return (paths, Some(why)),
        };
        let info = &region.prp_prinfo;
        let writes = info.pri_max_protection & VM_PROT_WRITE != 0 && info.pri_counts[SHARE_MODE] != SM_COW;
        paths.push((vnode_path(&region.prp_vip), writes, vnode_inode(&region.prp_vip)));
        let next = region.prp_prinfo.pri_address.saturating_add(region.prp_prinfo.pri_size);
        if next <= address {
            break;
        }
        address = next;
    }
    (paths, None)
}

fn vnode_inode(info: &libc::vnode_info_path) -> (u64, u64) {
    let stat = &info.vip_vi.vi_stat;
    inode((u64::from(stat.vst_dev), stat.vst_ino))
}

fn vnode_path(info: &libc::vnode_info_path) -> PathBuf {
    let bytes: &[libc::c_char] = info.vip_path.as_flattened();
    let text = unsafe { CStr::from_ptr(bytes.as_ptr()) };
    Path::new(&*text.to_string_lossy()).to_path_buf()
}

fn text(chars: &[libc::c_char]) -> Option<String> {
    let bytes: Vec<u8> = chars.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_listed_by_its_effective_user_id() {
        let me = std::process::id() as libc::c_int;
        let (pids, refused) = users_pids(unsafe { libc::geteuid() });
        assert!(pids.contains(&me) && refused.is_empty(), "{pids:?} {refused:?}");
    }

    /// `launchd` runs as root: the kernel refuses to show it to this user, yet says whose it is.
    #[test]
    fn a_root_process_the_kernel_refuses_is_passed_over_by_its_effective_user_id() {
        let uid = unsafe { libc::getuid() };
        assert_ne!(uid, 0, "the test runs as an ordinary user");
        assert!(matches!(info::<libc::proc_bsdinfo>(1, libc::PROC_PIDTBSDINFO, 0), Err(Refused { .. })));
        assert_eq!(effective_uid(1).ok(), Some(Some(0)));
        assert!(!leaves_view_incomplete(effective_uid(1), uid));
        assert_eq!(effective_uid(std::process::id() as libc::c_int).ok(), Some(Some(uid)));
    }

    #[test]
    fn a_refusal_leaves_the_view_incomplete_unless_the_process_runs_as_another_user_or_is_gone() {
        let unreadable = || Err(Refused { why: "refused".into(), errno: Some(libc::EPERM) });
        assert!(leaves_view_incomplete(Ok(Some(501)), 501), "this user's own process");
        assert!(leaves_view_incomplete(unreadable(), 501), "a user id that cannot be read");
        assert!(!leaves_view_incomplete(Ok(Some(0)), 501), "root, or a setuid program run as root");
        assert!(!leaves_view_incomplete(Ok(None), 501), "gone");
    }

    /// The scan answers for every process of this user here, a setuid `sudo` this user started included.
    #[test]
    fn a_scan_where_no_process_of_this_user_hides_is_complete() {
        let (_, refused) = scan(&[std::env::temp_dir()], &HashSet::new());
        let refused: Vec<_> = refused.into_iter().filter(|r| r.pid != std::process::id()).collect();
        assert!(refused.is_empty(), "{refused:?}");
    }
}
