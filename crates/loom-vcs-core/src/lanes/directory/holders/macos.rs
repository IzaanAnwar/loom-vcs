//! macOS: every process of this user, through `proc_pidinfo`: its current and root directories, each descriptor's
//! vnode path, and each file-backed mapping. Another user's processes, and descriptors held in Mach fileports or
//! `SCM_RIGHTS` messages, cannot be listed, which is why this is a veto and never a proof.

use std::ffi::{CStr, c_void};
use std::mem::size_of;
use std::path::{Path, PathBuf};

use crate::lanes::backend::{HeldBy, Holder};

const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
/// `PROC_PIDREGIONPATHINFO2`: the next region backed by a vnode, at or after an address.
const PROC_PIDREGIONPATHINFO2: libc::c_int = 22;
/// A process with more descriptors than this is listed up to it.
const MAX_FDS: usize = 1 << 16;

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

/// Processes of this user holding anything under any of `roots`, and whether every process could be inspected.
pub fn scan(roots: &[PathBuf]) -> (Vec<Holder>, bool) {
    let uid = unsafe { libc::getuid() };
    let mut holders = vec![];
    let mut complete = true;
    for pid in all_pids() {
        let Some(bsd) = info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO, 0) else {
            complete = false;
            continue;
        };
        if bsd.pbi_uid != uid {
            complete = false;
            continue;
        }
        let command = text(&bsd.pbi_name).filter(|n| !n.is_empty()).or_else(|| text(&bsd.pbi_comm)).unwrap_or_default();
        let mut add = |path: PathBuf, how| {
            if roots.iter().any(|root| path.starts_with(root))
                && !holders.iter().any(|h: &Holder| h.pid == pid as u32 && h.how == how)
            {
                holders.push(Holder { pid: pid as u32, command: command.clone(), how });
            }
        };
        if let Some(dirs) = info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO, 0) {
            for dir in [&dirs.pvi_cdir, &dirs.pvi_rdir] {
                add(vnode_path(dir), HeldBy::CurrentDirectory);
            }
        }
        for path in descriptor_paths(pid) {
            add(path, HeldBy::Descriptor);
        }
        for path in mapping_paths(pid) {
            add(path, HeldBy::Mapping);
        }
    }
    (holders, complete)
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

fn descriptor_paths(pid: libc::c_int) -> Vec<PathBuf> {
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
            paths.push(vnode_path(&unsafe { value.assume_init() }.pvip));
        }
    }
    paths
}

fn mapping_paths(pid: libc::c_int) -> Vec<PathBuf> {
    let mut paths = vec![];
    let mut address = 0u64;
    while let Some(region) = info::<ProcRegionWithPathInfo>(pid, PROC_PIDREGIONPATHINFO2, address) {
        paths.push(vnode_path(&region.prp_vip));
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
