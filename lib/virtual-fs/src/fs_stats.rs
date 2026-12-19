//! File-system statistics, as `statfs(2)` reports them.
//!
//! The field meanings and the constant values follow Linux, so a guest libc can
//! copy [`FsStats`] into its `struct statfs` and `struct statvfs` unchanged.

/// Statistics of the file system that holds a path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsStats {
    /// The Linux magic number of the file system type (see [`fs_type`]).
    pub fs_type: u64,
    /// The preferred I/O block size.
    pub bsize: u64,
    /// The fragment size; `blocks`, `bfree` and `bavail` count in this unit.
    pub frsize: u64,
    pub blocks: u64,
    pub bfree: u64,
    /// Free blocks available to an unprivileged user.
    pub bavail: u64,
    /// Inodes in total; 0 when the file system does not count them.
    pub files: u64,
    pub ffree: u64,
    /// An identifier of the file system, stable while it is mounted.
    pub fsid: u64,
    /// The longest file name.
    pub namemax: u64,
    /// Mount flags ([`flags`]).
    pub flags: u64,
}

/// Linux file system magic numbers (`linux/magic.h`), plus the values for host
/// file systems that Linux has no number for.
pub mod fs_type {
    pub const EXT4: u64 = 0xEF53;
    pub const XFS: u64 = 0x5846_5342;
    pub const BTRFS: u64 = 0x9123_683E;
    pub const TMPFS: u64 = 0x0102_1994;
    pub const OVERLAYFS: u64 = 0x794C_7630;
    pub const NFS: u64 = 0x6969;
    pub const NTFS: u64 = 0x5346_544E;
    pub const MSDOS: u64 = 0x4D44;
    pub const EXFAT: u64 = 0x2011_BAB0;
    pub const ZFS: u64 = 0x2FC1_2FC1;
    pub const F2FS: u64 = 0xF2F5_2010;
    pub const SQUASHFS: u64 = 0x7371_7368;
    pub const FUSE: u64 = 0x6573_5546;
    pub const SMB2: u64 = 0xFE53_4D42;
    pub const CIFS: u64 = 0xFF53_4D42;
    pub const PROC: u64 = 0x9FA0;
    pub const PIPEFS: u64 = 0x5049_5045;
    pub const SOCKFS: u64 = 0x534F_434B;
    pub const ANON_INODE: u64 = 0x0904_1934;
    pub const DEVPTS: u64 = 0x1CD1;
    /// Apple's APFS; Linux has no number for it ("APFS" in ASCII).
    pub const APFS: u64 = 0x4150_4653;
    /// Apple's HFS+, as Linux's hfsplus driver reports it.
    pub const HFSPLUS: u64 = 0x482B;
    /// A read-only package volume (a webc volume); WASIX's own number ("WEBC").
    pub const WEBC: u64 = 0x5745_4243;
    /// The type is not known.
    pub const UNKNOWN: u64 = 0;

    static ALL: &[u64] = &[
        EXT4, XFS, BTRFS, TMPFS, OVERLAYFS, NFS, NTFS, MSDOS, EXFAT, ZFS, F2FS, SQUASHFS, FUSE,
        SMB2, CIFS, PROC, PIPEFS, SOCKFS, ANON_INODE, DEVPTS, APFS, HFSPLUS, WEBC,
    ];

    /// The name a mount table shows for a type, as Linux's `/proc/mounts` does.
    pub fn name(fs_type: u64) -> &'static str {
        match fs_type {
            EXT4 => "ext4",
            XFS => "xfs",
            BTRFS => "btrfs",
            TMPFS => "tmpfs",
            OVERLAYFS => "overlay",
            NFS => "nfs",
            NTFS => "ntfs",
            MSDOS => "vfat",
            EXFAT => "exfat",
            ZFS => "zfs",
            F2FS => "f2fs",
            SQUASHFS => "squashfs",
            FUSE => "fuse",
            SMB2 => "smb3",
            CIFS => "cifs",
            PROC => "proc",
            PIPEFS => "pipefs",
            SOCKFS => "sockfs",
            ANON_INODE => "anon_inodefs",
            DEVPTS => "devpts",
            APFS => "apfs",
            HFSPLUS => "hfsplus",
            WEBC => "webcfs",
            _ => "unknown",
        }
    }

    /// The type for a type name as macOS and the BSDs report it (`f_fstypename`)
    /// and as Windows reports it (`GetVolumeInformationW`).
    pub fn from_name(name: &str) -> u64 {
        let name = name.to_ascii_lowercase();
        if let Some(t) = ALL.iter().copied().find(|t| self::name(*t) == name) {
            return t;
        }
        match name.as_str() {
            "ext2" | "ext3" | "ext4" => EXT4,
            "xfs" => XFS,
            "btrfs" => BTRFS,
            "tmpfs" => TMPFS,
            "overlay" => OVERLAYFS,
            "nfs" => NFS,
            "ntfs" | "refs" => NTFS,
            "msdos" | "fat" | "fat32" | "vfat" => MSDOS,
            "exfat" => EXFAT,
            "zfs" => ZFS,
            "apfs" => APFS,
            "hfs" => HFSPLUS,
            "smbfs" => SMB2,
            "osxfuse" | "macfuse" | "fusefs" => FUSE,
            _ => UNKNOWN,
        }
    }
}

/// Mount flags (`ST_*` of `statvfs`, Linux values).
pub mod flags {
    pub const RDONLY: u64 = 1;
    pub const NOSUID: u64 = 2;
    pub const NODEV: u64 = 4;
    pub const NOEXEC: u64 = 8;
    pub const NOATIME: u64 = 1024;
}

/// The longest file name, when a file system does not say.
pub const DEFAULT_NAMEMAX: u64 = 255;

/// The block size the in-memory file systems report.
pub const MEMORY_BLOCK_SIZE: u64 = 4096;

/// The host's physical memory in bytes; 0 when the host does not say.
pub fn host_memory_bytes() -> u64 {
    #[cfg(all(unix, feature = "host-fs"))]
    {
        // SAFETY: sysconf only reads configuration values.
        let (pages, page_size) = unsafe {
            (
                libc::sysconf(libc::_SC_PHYS_PAGES),
                libc::sysconf(libc::_SC_PAGESIZE),
            )
        };
        if pages > 0 && page_size > 0 {
            return pages as u64 * page_size as u64;
        }
        0
    }
    #[cfg(all(windows, feature = "host-fs"))]
    {
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: the struct is plain data; dwLength is set as the API requires.
        unsafe {
            let mut status: MEMORYSTATUSEX = std::mem::zeroed();
            status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut status) != 0 {
                return status.ullTotalPhys;
            }
        }
        0
    }
    #[cfg(not(all(any(unix, windows), feature = "host-fs")))]
    {
        0
    }
}

impl FsStats {
    /// Statistics of an in-memory file system: `used` bytes taken, `total` bytes
    /// it may hold.
    pub fn memory(fs_type: u64, used: u64, total: u64, fsid: u64) -> Self {
        let total = total.max(used);
        let blocks = total.div_ceil(MEMORY_BLOCK_SIZE);
        let used_blocks = used.div_ceil(MEMORY_BLOCK_SIZE);
        let free = blocks - used_blocks;
        Self {
            fs_type,
            bsize: MEMORY_BLOCK_SIZE,
            frsize: MEMORY_BLOCK_SIZE,
            blocks,
            bfree: free,
            bavail: free,
            files: 0,
            ffree: 0,
            fsid,
            namemax: DEFAULT_NAMEMAX,
            flags: 0,
        }
    }

    /// The same statistics with the read-only flag set.
    pub fn read_only(mut self) -> Self {
        self.flags |= flags::RDONLY;
        self
    }

    pub fn is_read_only(&self) -> bool {
        self.flags & flags::RDONLY != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_stats_count_used_and_free_blocks() {
        let s = FsStats::memory(fs_type::TMPFS, 4096 * 3 + 1, 4096 * 10, 7);
        assert_eq!((s.bsize, s.frsize), (4096, 4096));
        assert_eq!(s.blocks, 10);
        assert_eq!(s.bfree, 6);
        assert_eq!(s.bavail, 6);
        assert_eq!(s.fsid, 7);
        assert!(!s.is_read_only());
        assert!(s.read_only().is_read_only());
    }

    #[test]
    fn memory_stats_never_report_more_used_than_total() {
        let s = FsStats::memory(fs_type::TMPFS, 8192, 0, 0);
        assert_eq!(s.blocks, 2);
        assert_eq!(s.bfree, 0);
    }

    #[test]
    fn type_names_round_trip() {
        for t in [
            fs_type::EXT4,
            fs_type::TMPFS,
            fs_type::APFS,
            fs_type::NTFS,
            fs_type::WEBC,
        ] {
            assert_eq!(
                fs_type::from_name(fs_type::name(t)),
                t,
                "{}",
                fs_type::name(t)
            );
        }
        assert_eq!(fs_type::from_name("APFS"), fs_type::APFS);
        assert_eq!(fs_type::name(12345), "unknown");
    }
}
