//! The facts `decide::locality` judges a copy's volume by. The file system's type, and on macOS whether the volume is
//! local and on a disk, come from `fstatfs` on the set-aside area's own descriptor. Whether this machine exports the
//! volume is read again at every run, since an export can begin while loom runs: an export of the volume's folder or
//! a folder above it, or of another folder on its device, counts, and so does what says so being unreadable.

use std::io;
use std::os::fd::{AsRawFd as _, BorrowedFd};
use std::path::{Path, PathBuf};

use crate::lanes::decide::locality::{Export, Platform, VolumeFacts};

/// `facts`, as `Settings::volume` gives them.
pub fn volume(dir: BorrowedFd<'_>, path: &Path) -> crate::Result<VolumeFacts> {
    facts(dir, path).map_err(crate::Error::io("read what the copies' volume is"))
}

/// The facts of the volume holding the directory `dir`, whose path is `path`, with leases not tried.
#[allow(clippy::unnecessary_cast, reason = "st_dev is unsigned on Linux and signed on macOS")]
pub fn facts(dir: BorrowedFd<'_>, path: &Path) -> io::Result<VolumeFacts> {
    let mut st = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    if unsafe { libc::fstatfs(dir.as_raw_fd(), st.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let st = unsafe { st.assume_init() };
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    if unsafe { libc::fstat(dir.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let dev = device(unsafe { stat.assume_init() }.st_dev as u64);
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok(platform_facts(&st, dev, &path))
}

#[cfg(target_os = "linux")]
#[allow(clippy::unnecessary_cast, reason = "f_type's width differs between Linux targets")]
fn platform_facts(st: &libc::statfs, dev: u64, path: &Path) -> VolumeFacts {
    let magic = (st.f_type as u64) & 0xFFFF_FFFF;
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let (type_name, volume) = match mount_of(&mounts, dev, path) {
        Some(Mount { point, fs, source }) => (fs.clone(), format!("{fs} {source} at {}", point.display())),
        None => (format!("{magic:#x}"), format!("the volume of {}", path.display())),
    };
    VolumeFacts {
        platform: Platform::Linux,
        magic,
        type_name,
        mnt_local: false,
        from_disk: false,
        exported: nfs_export(path, dev).or_else(|| ganesha_export(path, dev)),
        leases: false,
        volume,
    }
}

/// `MNT_LOCAL` from `<sys/mount.h>`.
#[cfg(target_os = "macos")]
const MNT_LOCAL: u32 = 0x0000_1000;

#[cfg(target_os = "macos")]
fn platform_facts(st: &libc::statfs, dev: u64, path: &Path) -> VolumeFacts {
    let text = |chars: &[libc::c_char]| {
        let bytes: Vec<u8> = chars.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let (type_name, from, on) = (text(&st.f_fstypename), text(&st.f_mntfromname), text(&st.f_mntonname));
    let exported = match std::fs::read_to_string("/etc/exports") {
        Ok(exports) => covers(&mac_exports(&exports), path, dev).then_some(Export::Nfs),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => Some(Export::Unknown(format!("/etc/exports: {e}"))),
    };
    VolumeFacts {
        platform: Platform::MacOs,
        magic: 0,
        mnt_local: st.f_flags & MNT_LOCAL != 0,
        from_disk: from.starts_with("/dev/disk"),
        exported,
        leases: false,
        volume: format!("{type_name} {from} at {on}"),
        type_name,
    }
}

/// A device number as `stat` gives it, whatever its width.
#[cfg(target_os = "linux")]
fn device(dev: u64) -> u64 {
    dev
}

/// A device number as `stat` gives it: macOS's is 32 bits, which a widening may have signed.
#[cfg(target_os = "macos")]
fn device(dev: u64) -> u64 {
    dev & 0xFFFF_FFFF
}

/// Whether one of `exports` is `path`, a folder above it, or on its device `dev`.
fn covers(exports: &[PathBuf], path: &Path, dev: u64) -> bool {
    exports.iter().any(|export| {
        let export = std::fs::canonicalize(export).unwrap_or_else(|_| export.clone());
        path.starts_with(&export)
            || std::fs::metadata(&export).is_ok_and(|m| device(std::os::unix::fs::MetadataExt::dev(&m)) == dev)
    })
}

/// Linux's kernel NFS server: the exports it serves now, else the table it would serve, else whether it runs.
#[cfg(target_os = "linux")]
fn nfs_export(path: &Path, dev: u64) -> Option<Export> {
    let table = match std::fs::read_to_string("/proc/fs/nfs/exports") {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => match std::fs::read_to_string("/var/lib/nfs/etab") {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
            Err(e) => {
                let threads = std::fs::read_to_string("/proc/fs/nfsd/threads").unwrap_or_default();
                let runs = threads.trim().parse::<u32>().is_ok_and(|n| n > 0);
                return runs.then(|| Export::Unknown(format!("nfsd runs and /var/lib/nfs/etab: {e}")));
            }
        },
        Err(e) => return Some(Export::Unknown(format!("/proc/fs/nfs/exports: {e}"))),
    };
    covers(&nfs_exports(&table), path, dev).then_some(Export::Nfs)
}

/// nfs-ganesha, judged by its configuration alone: a server that is not running now may start at any time.
#[cfg(target_os = "linux")]
fn ganesha_export(path: &Path, dev: u64) -> Option<Export> {
    let config = match std::fs::read_to_string("/etc/ganesha/ganesha.conf") {
        Ok(config) => config,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => return Some(Export::Unknown(format!("/etc/ganesha/ganesha.conf: {e}"))),
    };
    match ganesha_exports(&config) {
        Some(exports) => covers(&exports, path, dev).then_some(Export::Ganesha),
        None => Some(Export::Unknown("/etc/ganesha/ganesha.conf includes other files".into())),
    }
}

/// The exported paths of `/proc/fs/nfs/exports` or `etab`: the first field of each line, with `\ooo` escapes.
#[cfg(target_os = "linux")]
fn nfs_exports(table: &str) -> Vec<PathBuf> {
    table
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_whitespace().next())
        .map(|field| PathBuf::from(unescape(field)))
        .collect()
}

/// The `Path` of each export in an nfs-ganesha configuration; `None` when it includes another file, which is not
/// read.
#[cfg(target_os = "linux")]
fn ganesha_exports(config: &str) -> Option<Vec<PathBuf>> {
    let mut paths = vec![];
    for line in config.lines() {
        let line = line.split('#').next().unwrap_or_default();
        if line.trim_start().starts_with("%include") {
            return None;
        }
        for statement in line.split(';') {
            let Some((key, value)) = statement.split_once('=') else { continue };
            let key = key.trim().rsplit(['{', ' ', '\t']).next().unwrap_or_default();
            if key.eq_ignore_ascii_case("path") {
                paths.push(PathBuf::from(value.trim().trim_matches('"')));
            }
        }
    }
    Some(paths)
}

/// The paths each line of a macOS `/etc/exports` exports: those before its first option, a line ending in `\`
/// going on to the next.
#[cfg(target_os = "macos")]
fn mac_exports(exports: &str) -> Vec<PathBuf> {
    let joined = exports.replace("\\\n", " ");
    joined
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .flat_map(|line| line.split_whitespace().take_while(|field| !field.starts_with('-')))
        .map(|field| PathBuf::from(field.trim_matches('"')))
        .collect()
}

/// `\ooo` escapes, as the kernel writes a space or a tab in a path.
#[cfg(target_os = "linux")]
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let octal = bytes.get(i + 1..i + 4).filter(|d| d.iter().all(|b| (b'0'..=b'7').contains(b)));
        match (bytes[i], octal) {
            (b'\\', Some(digits)) => {
                out.push(digits.iter().fold(0u8, |n, d| n.wrapping_mul(8).wrapping_add(d - b'0')));
                i += 4;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A mount as `/proc/self/mountinfo` gives it.
#[cfg(target_os = "linux")]
struct Mount {
    point: PathBuf,
    fs: String,
    source: String,
}

/// The mount on device `dev` whose point is the longest one above `path`.
#[cfg(target_os = "linux")]
fn mount_of(mountinfo: &str, dev: u64, path: &Path) -> Option<Mount> {
    let wanted = format!("{}:{}", libc::major(dev), libc::minor(dev));
    mountinfo
        .lines()
        .filter_map(|line| {
            let (fields, rest) = line.split_once(" - ")?;
            let fields: Vec<&str> = fields.split(' ').collect();
            let mut rest = rest.split(' ');
            let (fs, source) = (rest.next()?, rest.next()?);
            let point = PathBuf::from(unescape(fields.get(4)?));
            (*fields.get(2)? == wanted && path.starts_with(&point)).then(|| Mount {
                point,
                fs: fs.to_string(),
                source: unescape(source),
            })
        })
        .max_by_key(|mount| mount.point.as_os_str().len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernel_s_export_tables_give_their_paths_unescaped() {
        let proc =
            "# Version 1.1\n# Path Client(Flags) # IPs\n/srv/a\tlocalhost(rw,no_subtree_check)\n/srv/b\\040c\t*(ro)\n";
        assert_eq!(nfs_exports(proc), [PathBuf::from("/srv/a"), PathBuf::from("/srv/b c")]);
        assert_eq!(nfs_exports("/x\t*(rw,sync)\n"), [PathBuf::from("/x")], "an etab line");
        assert_eq!(nfs_exports(""), Vec::<PathBuf>::new());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_ganesha_configuration_gives_each_export_s_path_and_none_when_it_includes_another_file() {
        let config = r#"
EXPORT {
    Export_Id = 1;
    Path = "/srv/one";   # the first
    Pseudo = /one;
}
EXPORT { Export_Id = 2; path = /srv/two; Access_Type = RW; }
# Path = /commented;
"#;
        assert_eq!(ganesha_exports(config), Some(vec![PathBuf::from("/srv/one"), PathBuf::from("/srv/two")]));
        assert_eq!(ganesha_exports("%include \"/etc/ganesha/more.conf\"\n"), None);
        assert_eq!(ganesha_exports("NFS_CORE_PARAM { Protocols = 4; }\n"), Some(vec![]));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_mac_exports_file_gives_the_paths_before_each_line_s_options() {
        let exports = "# exports\n/Users/a /Users/b -maproot=root -network 10.0.0.0\n/Volumes/d \\\n  -ro host\n";
        assert_eq!(
            mac_exports(exports),
            [PathBuf::from("/Users/a"), PathBuf::from("/Users/b"), PathBuf::from("/Volumes/d")]
        );
    }

    #[test]
    fn an_export_covers_its_folder_the_folders_under_it_and_its_device() {
        let scratch = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(scratch.path()).unwrap();
        let inner = root.join("area");
        std::fs::create_dir(&inner).unwrap();
        let other = root.join("other");
        std::fs::create_dir(&other).unwrap();
        let dev = device(std::os::unix::fs::MetadataExt::dev(&std::fs::metadata(&inner).unwrap()));
        assert!(covers(std::slice::from_ref(&root), &inner, dev), "a folder above");
        assert!(covers(std::slice::from_ref(&inner), &inner, dev), "the folder itself");
        assert!(covers(&[other], &inner, dev), "another folder on its device");
        assert!(!covers(&[PathBuf::from("/no/such/export")], &inner, dev + 1), "elsewhere, on no device");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_mount_table_names_the_volume_of_a_path() {
        let info = "22 1 0:21 / /proc rw - proc proc rw\n\
                    25 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
                    40 25 0:50 / /mnt/my\\040share rw - fuse.sshfs host:/x rw\n";
        let fuse = mount_of(info, libc::makedev(0, 50), Path::new("/mnt/my share/a")).unwrap();
        assert_eq!(
            (fuse.fs.as_str(), fuse.source.as_str(), fuse.point),
            ("fuse.sshfs", "host:/x", "/mnt/my share".into())
        );
        let root = mount_of(info, libc::makedev(8, 1), Path::new("/home/a")).unwrap();
        assert_eq!(root.fs, "ext4");
        assert!(mount_of(info, libc::makedev(9, 9), Path::new("/home/a")).is_none());
    }

    #[test]
    fn the_temporary_folder_s_volume_has_a_type_and_words() {
        let scratch = tempfile::tempdir().unwrap();
        let dir = std::fs::File::open(scratch.path()).unwrap();
        let facts = facts(std::os::fd::AsFd::as_fd(&dir), scratch.path()).unwrap();
        assert!(!facts.type_name.is_empty() && !facts.volume.is_empty(), "{facts:?}");
    }
}
