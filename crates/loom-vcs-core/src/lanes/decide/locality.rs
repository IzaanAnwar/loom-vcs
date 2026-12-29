//! What freeing may rest on in a copy's volume. A proof reaches only as far as the machine that gives it, so a
//! set-aside file is freed only on a volume this machine alone writes: a local file system on the allow list, which
//! this machine does not export. Only the file system's type says that, and no FUSE server can choose it; a list of
//! the file systems to refuse would let every new network or FUSE one through. On Linux the proof is a write lease;
//! macOS gives no ordinary process leases, so there it is a scan of this user's processes. Anything else is unproven:
//! every retired generation there is kept whole.

/// The kernel the facts come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
    Other,
}

/// What a backend read of a volume, once per run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeFacts {
    pub platform: Platform,
    /// Linux: `f_type` from `fstatfs`.
    pub magic: u64,
    /// The file system's name: macOS `f_fstypename`; on Linux the one the mount table gives, for the report.
    pub type_name: String,
    /// macOS: `MNT_LOCAL`.
    pub mnt_local: bool,
    /// macOS: the volume is mounted from a `/dev/disk` device.
    pub from_disk: bool,
    /// This machine exports the volume, or may.
    pub exported: Option<Export>,
    /// Linux: the volume grants write leases as freeing needs them.
    pub leases: bool,
    /// The volume in words: its type, source and mount point.
    pub volume: String,
}

/// How this machine exports a volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Export {
    /// The kernel's NFS server lists it, or a folder above it, or another folder on its device.
    Nfs,
    /// nfs-ganesha's configuration names it or a folder above it.
    Ganesha,
    /// What says whether it is exported could not be read, which counts as exported.
    Unknown(String),
}

/// What freeing rests on in a volume.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// A write lease on each file, which the kernel refuses while any other open file description has it.
    Lease,
    /// A complete scan of this user's processes that sees no holder.
    Scan,
    /// Nothing: every retired generation there is kept whole.
    Unproven(Unproven),
}

/// Why nothing in a volume proves a file unused, and the volume, for the report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unproven {
    pub volume: String,
    pub why: Why,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Why {
    /// Its server, or the machine behind it, writes files this kernel never sees opened.
    Fuse,
    /// Its layers can be written below it, and a lease taken through it misses a mapping of a layer's file.
    Overlay,
    /// Another machine can write it.
    Network(String),
    /// A local file system loom does not know to be written by this machine alone.
    NotAllowListed(String),
    /// macOS does not mark it local.
    NotLocal,
    /// macOS mounts it from something other than a local disk.
    NotADisk,
    Exported(Export),
    /// It does not grant write leases as freeing needs them.
    NoLeases,
}

/// Linux `f_type` values of the file systems a lease covers: ext2, ext3 and ext4, XFS, btrfs, tmpfs, f2fs, bcachefs and
/// ZFS.
const LOCAL: [u64; 7] = [0xEF53, 0x5846_5342, 0x9123_683E, 0x0102_1994, 0xF2F5_2010, 0xCA45_1A4E, 0x2FC1_2FC1];
/// Every FUSE mount, virtiofs included: the kernel sets it, not the server.
const FUSE: u64 = 0x6573_5546;
const OVERLAY: u64 = 0x794C_7630;
/// NFS, SMB 2 and CIFS, CephFS, 9p, vboxsf, AFS, Lustre, GPFS, CODA and OCFS2, which other machines write.
const NETWORK: [u64; 11] = [
    0x6969,
    0xFE53_4D42,
    0xFF53_4D42,
    0x00C3_6400,
    0x0102_1997,
    0x786F_4256,
    0x5346_414F,
    0x0BD0_0BD0,
    0x4750_4653,
    0x7375_7245,
    0x7461_636F,
];
/// macOS file systems another machine or a FUSE server writes.
const MAC_NETWORK: [&str; 6] = ["nfs", "smbfs", "afpfs", "webdav", "cifs", "ftp"];
const MAC_FUSE: [&str; 3] = ["macfuse", "osxfuse", "fuse"];

/// What freeing may rest on in the volume `facts` describe.
pub fn locality(facts: &VolumeFacts) -> Reach {
    match why_unproven(facts) {
        Some(why) => Reach::Unproven(Unproven { volume: facts.volume.clone(), why }),
        None if facts.platform == Platform::MacOs => Reach::Scan,
        None => Reach::Lease,
    }
}

fn why_unproven(facts: &VolumeFacts) -> Option<Why> {
    let name = || facts.type_name.clone();
    let kind = match facts.platform {
        Platform::Linux => match facts.magic {
            FUSE => Some(Why::Fuse),
            OVERLAY => Some(Why::Overlay),
            magic if NETWORK.contains(&magic) => Some(Why::Network(name())),
            magic if !LOCAL.contains(&magic) => Some(Why::NotAllowListed(name())),
            _ => None,
        },
        Platform::MacOs => match facts.type_name.as_str() {
            fs if MAC_FUSE.iter().any(|f| fs.starts_with(f)) => Some(Why::Fuse),
            fs if MAC_NETWORK.contains(&fs) => Some(Why::Network(name())),
            "apfs" | "hfs" if !facts.mnt_local => Some(Why::NotLocal),
            "apfs" | "hfs" if !facts.from_disk => Some(Why::NotADisk),
            "apfs" | "hfs" => None,
            _ => Some(Why::NotAllowListed(name())),
        },
        Platform::Other => Some(Why::NotAllowListed(name())),
    };
    kind.or_else(|| facts.exported.clone().map(Why::Exported))
        .or_else(|| (facts.platform == Platform::Linux && !facts.leases).then_some(Why::NoLeases))
}

impl std::fmt::Display for Export {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nfs => f.write_str("this machine exports it over NFS"),
            Self::Ganesha => f.write_str("nfs-ganesha on this machine exports it"),
            Self::Unknown(why) => write!(f, "this machine may export it: {why}"),
        }
    }
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fuse => f.write_str("it is a FUSE file system, which its server or a host behind it also writes"),
            Self::Overlay => f.write_str("it is an overlay, whose layers can be written below it"),
            Self::Network(fs) => write!(f, "it is {fs}, which another machine can write"),
            Self::NotAllowListed(fs) => write!(f, "{fs} is not a file system loom knows only this machine writes"),
            Self::NotLocal => f.write_str("macOS does not mark it local"),
            Self::NotADisk => f.write_str("it is not on a local disk"),
            Self::Exported(export) => std::fmt::Display::fmt(export, f),
            Self::NoLeases => f.write_str("it does not grant write leases as freeing needs them"),
        }
    }
}

impl Unproven {
    /// What a person can do so that a later prune frees what this volume keeps.
    pub fn next_step(&self) -> &'static str {
        match self.why {
            Why::NoLeases => "put the copies on a local ext4, XFS or btrfs volume that grants write leases",
            _ => {
                "put the copies on a local volume: in a container a named volume or a tmpfs, not a folder the host \
                 shares in; in WSL the home folder, not /mnt/c"
            }
        }
    }
}

impl std::fmt::Display for Unproven {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {}, so a prune keeps every retired generation there whole; {}",
            self.volume,
            self.why,
            self.next_step()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linux(magic: u64, type_name: &str) -> VolumeFacts {
        VolumeFacts {
            platform: Platform::Linux,
            magic,
            type_name: type_name.into(),
            mnt_local: false,
            from_disk: false,
            exported: None,
            leases: true,
            volume: format!("{type_name} at /v"),
        }
    }

    fn mac(type_name: &str, mnt_local: bool, from_disk: bool) -> VolumeFacts {
        VolumeFacts { platform: Platform::MacOs, mnt_local, from_disk, leases: false, ..linux(0, type_name) }
    }

    fn why(facts: &VolumeFacts) -> Option<Why> {
        match locality(facts) {
            Reach::Unproven(unproven) => Some(unproven.why),
            Reach::Lease | Reach::Scan => None,
        }
    }

    #[test]
    fn a_linux_volume_rests_on_a_lease_only_when_its_type_is_local_and_nothing_exports_it() {
        for (magic, name) in [
            (0xEF53, "ext4"),
            (0x5846_5342, "xfs"),
            (0x9123_683E, "btrfs"),
            (0x0102_1994, "tmpfs"),
            (0xF2F5_2010, "f2fs"),
            (0xCA45_1A4E, "bcachefs"),
            (0x2FC1_2FC1, "zfs"),
        ] {
            assert_eq!(locality(&linux(magic, name)), Reach::Lease, "{name}");
        }
        assert_eq!(why(&linux(FUSE, "fuse.sshfs")), Some(Why::Fuse));
        assert_eq!(why(&linux(FUSE, "virtiofs")), Some(Why::Fuse), "virtiofs is FUSE to the kernel");
        assert_eq!(why(&linux(OVERLAY, "overlay")), Some(Why::Overlay));
        for (magic, name) in [(0x6969, "nfs"), (0xFE53_4D42, "smb3"), (0x00C3_6400, "ceph"), (0x0102_1997, "9p")] {
            assert_eq!(why(&linux(magic, name)), Some(Why::Network(name.into())), "{name}");
        }
        assert_eq!(why(&linux(0x786F_4256, "vboxsf")), Some(Why::Network("vboxsf".into())));
        assert_eq!(why(&linux(0x1234_5678, "newfs")), Some(Why::NotAllowListed("newfs".into())), "an unknown type");
        let exported = VolumeFacts { exported: Some(Export::Nfs), ..linux(0xEF53, "ext4") };
        assert_eq!(why(&exported), Some(Why::Exported(Export::Nfs)));
        let unreadable = VolumeFacts { exported: Some(Export::Unknown("etab".into())), ..linux(0xEF53, "ext4") };
        assert_eq!(why(&unreadable), Some(Why::Exported(Export::Unknown("etab".into()))));
        let no_leases = VolumeFacts { leases: false, ..linux(0xEF53, "ext4") };
        assert_eq!(why(&no_leases), Some(Why::NoLeases));
        let fuse_no_leases = VolumeFacts { leases: false, ..linux(FUSE, "fuse") };
        assert_eq!(why(&fuse_no_leases), Some(Why::Fuse), "the type is the first reason");
    }

    #[test]
    fn a_mac_volume_rests_on_the_scan_only_when_it_is_apfs_or_hfs_on_a_local_disk_and_unexported() {
        assert_eq!(locality(&mac("apfs", true, true)), Reach::Scan);
        assert_eq!(locality(&mac("hfs", true, true)), Reach::Scan);
        assert_eq!(why(&mac("apfs", false, true)), Some(Why::NotLocal));
        assert_eq!(why(&mac("apfs", true, false)), Some(Why::NotADisk));
        assert_eq!(why(&mac("macfuse", true, true)), Some(Why::Fuse), "macFUSE's -o local sets MNT_LOCAL");
        assert_eq!(why(&mac("nfs", false, false)), Some(Why::Network("nfs".into())));
        assert_eq!(why(&mac("smbfs", false, false)), Some(Why::Network("smbfs".into())));
        assert_eq!(why(&mac("exfat", true, true)), Some(Why::NotAllowListed("exfat".into())));
        let exported = VolumeFacts { exported: Some(Export::Nfs), ..mac("apfs", true, true) };
        assert_eq!(why(&exported), Some(Why::Exported(Export::Nfs)));
    }

    #[test]
    fn another_platform_proves_nothing() {
        let facts = VolumeFacts { platform: Platform::Other, ..linux(0xEF53, "ntfs") };
        assert_eq!(why(&facts), Some(Why::NotAllowListed("ntfs".into())));
    }

    #[test]
    fn the_report_names_the_volume_the_reason_and_the_next_step() {
        let Reach::Unproven(unproven) = locality(&linux(FUSE, "virtiofs")) else { panic!("virtiofs proves nothing") };
        let said = unproven.to_string();
        assert!(said.starts_with("virtiofs at /v: it is a FUSE file system"), "{said}");
        assert!(said.contains("keeps every retired generation there whole") && said.contains("named volume"), "{said}");
        let no_leases = VolumeFacts { leases: false, ..linux(0xEF53, "ext4") };
        let Reach::Unproven(unproven) = locality(&no_leases) else { panic!("no leases proves nothing") };
        assert!(unproven.to_string().ends_with("that grants write leases"), "{unproven}");
    }
}
