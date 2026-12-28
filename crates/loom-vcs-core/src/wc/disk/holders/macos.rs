//! macOS: every process of this user, through `proc_pidinfo`: its current and root directories, each descriptor's
//! vnode path, and each file-backed mapping. Another user's processes are passed over, and descriptors held in Mach
//! fileports or `SCM_RIGHTS` messages cannot be listed.

use std::ffi::{CStr, c_void};
use std::mem::size_of;
use std::path::{Path, PathBuf};

use super::Sighting;
use crate::lanes::backend::HeldBy;

const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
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

/// What processes of this user hold under any of `roots`, and whether every one of them could be inspected.
pub(super) fn scan(roots: &[PathBuf]) -> (Vec<Sighting>, bool) {
    let uid = unsafe { libc::getuid() };
    let mut sightings = vec![];
    let mut complete = true;
    for pid in all_pids() {
        // A process gone since the listing, or another user's, which the kernel does not describe to this one.
        let Some(bsd) = info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO, 0) else { continue };
        // A zombie has let go of everything it held.
        if bsd.pbi_uid != uid || bsd.pbi_status == libc::SZOMB {
            continue;
        }
        let command = text(&bsd.pbi_name).filter(|n| !n.is_empty()).or_else(|| text(&bsd.pbi_comm)).unwrap_or_default();
        let mut add = |path: PathBuf, how, writes| {
            if roots.iter().any(|root| path.starts_with(root)) {
                sightings.push(Sighting { pid: pid as u32, command: command.clone(), how, path, writes });
            }
        };
        // A process of this user that cannot be described makes the view incomplete, unless it is gone or the kernel
        // refuses this user even a signal to it, which marks it privileged.
        let Some(dirs) = info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO, 0) else {
            complete &= unsafe { libc::kill(pid, 0) } != 0;
            continue;
        };
        for dir in [&dirs.pvi_cdir, &dirs.pvi_rdir] {
            add(vnode_path(dir), HeldBy::CurrentDirectory, false);
        }
        for (path, writes) in descriptors(pid) {
            add(path, HeldBy::Descriptor, writes);
        }
        for (path, writes) in mappings(pid) {
            add(path, HeldBy::Mapping, writes);
        }
    }
    (sightings, complete)
}

fn all_pids() -> Vec<libc::c_int> {
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return vec![];
    }
    let mut pids = vec![0 as libc::c_int; count as usize + 64];
    let bytes = (pids.len() * size_of::<libc::c_int>()) as libc::c_int;
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(count.max(0) as usize);
    pids
}

/// One fixed-size `proc_pidinfo` answer, or `None` when the process is gone or not ours to read.
fn info<T>(pid: libc::c_int, flavor: libc::c_int, arg: u64) -> Option<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let size = size_of::<T>() as libc::c_int;
    let got = unsafe { libc::proc_pidinfo(pid, flavor, arg, value.as_mut_ptr().cast::<c_void>(), size) };
    (got == size).then(|| unsafe { value.assume_init() })
}

/// Each descriptor's file, and whether it was opened for writing.
fn descriptors(pid: libc::c_int) -> Vec<(PathBuf, bool)> {
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; 256];
    loop {
        let bytes = (fds.len() * size_of::<libc::proc_fdinfo>()) as libc::c_int;
        let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
        if got <= 0 {
            return vec![];
        }
        let listed = got as usize / size_of::<libc::proc_fdinfo>();
        if listed < fds.len() || fds.len() >= MAX_FDS {
            fds.truncate(listed);
            break;
        }
        fds.resize(fds.len() * 4, libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 });
    }
    let mut paths = vec![];
    for fd in fds.iter().filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32) {
        let mut value = std::mem::MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
        let size = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
        let got =
            unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDVNODEPATHINFO, value.as_mut_ptr().cast(), size) };
        if got == size {
            let info = unsafe { value.assume_init() };
            paths.push((vnode_path(&info.pvip), info.pfi.fi_openflags & FWRITE != 0));
        }
    }
    paths
}

/// Each file-backed region's file, and whether writes through it can reach the file: it may be made writable, and it is
/// not a private copy no write has touched. A shared region's share mode varies with how many processes map it, so
/// every mode but `SM_COW` counts as writing: reading a file again costs only the read.
fn mappings(pid: libc::c_int) -> Vec<(PathBuf, bool)> {
    let mut paths = vec![];
    let mut address = 0u64;
    while let Some(region) = info::<ProcRegionWithPathInfo>(pid, PROC_PIDREGIONPATHINFO2, address) {
        let info = &region.prp_prinfo;
        let writes = info.pri_max_protection & VM_PROT_WRITE != 0 && info.pri_counts[SHARE_MODE] != SM_COW;
        paths.push((vnode_path(&region.prp_vip), writes));
        let next = region.prp_prinfo.pri_address.saturating_add(region.prp_prinfo.pri_size);
        if next <= address {
            break;
        }
        address = next;
    }
    paths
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
