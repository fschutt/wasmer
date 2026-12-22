//! `statfs` of a host path: the host's own numbers for the file system that holds it.

use std::io;
use std::path::Path;

use crate::fs_stats::{DEFAULT_NAMEMAX, FsStats, flags};

/// Statistics of the host file system that holds `path`.
pub fn host_statfs(path: &Path) -> io::Result<FsStats> {
    imp::statfs(path)
}

/// Statistics of the host file system that holds an open file, also after
/// the file was unlinked (`fstatfs`). `Unsupported` where the host has no
/// such call wired up here (only Linux has).
pub fn host_fstatfs(file: &std::fs::File) -> io::Result<FsStats> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        imp::fstatfs(file)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = file;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use super::*;
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    pub fn statfs(path: &Path) -> io::Result<FsStats> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: c is a valid C string; s and v are written before they are read.
        let (s, v) = unsafe {
            let mut s: libc::statfs = std::mem::zeroed();
            if libc::statfs(c.as_ptr(), &mut s) != 0 {
                return Err(io::Error::last_os_error());
            }
            // statfs(2) has the mount flags too, but libc's struct statfs does not
            // name that field on every target; statvfs(3) carries them as f_flag.
            let mut v: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c.as_ptr(), &mut v) != 0 {
                return Err(io::Error::last_os_error());
            }
            (s, v)
        };
        Ok(build(&s, v.f_flag as u64, std::fs::metadata(path)?.dev()))
    }

    pub fn fstatfs(file: &std::fs::File) -> io::Result<FsStats> {
        let fd = file.as_raw_fd();
        // SAFETY: fd is open for the life of `file`; s and v are written before they are read.
        let (s, v) = unsafe {
            let mut s: libc::statfs = std::mem::zeroed();
            if libc::fstatfs(fd, &mut s) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut v: libc::statvfs = std::mem::zeroed();
            if libc::fstatvfs(fd, &mut v) != 0 {
                return Err(io::Error::last_os_error());
            }
            (s, v)
        };
        Ok(build(&s, v.f_flag as u64, file.metadata()?.dev()))
    }

    fn build(s: &libc::statfs, f: u64, fsid: u64) -> FsStats {
        let mut st_flags = 0;
        for (linux, ours) in [
            (libc::ST_RDONLY, flags::RDONLY),
            (libc::ST_NOSUID, flags::NOSUID),
            (libc::ST_NODEV, flags::NODEV),
            (libc::ST_NOEXEC, flags::NOEXEC),
            (libc::ST_NOATIME, flags::NOATIME),
        ] {
            if f & linux as u64 != 0 {
                st_flags |= ours;
            }
        }
        FsStats {
            fs_type: s.f_type as u64,
            bsize: s.f_bsize as u64,
            frsize: if s.f_frsize > 0 {
                s.f_frsize as u64
            } else {
                s.f_bsize as u64
            },
            blocks: s.f_blocks as u64,
            bfree: s.f_bfree as u64,
            bavail: s.f_bavail as u64,
            files: s.f_files as u64,
            ffree: s.f_ffree as u64,
            fsid,
            namemax: if s.f_namelen > 0 {
                s.f_namelen as u64
            } else {
                DEFAULT_NAMEMAX
            },
            flags: st_flags,
        }
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
mod imp {
    use super::*;
    use crate::fs_stats::fs_type;
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    pub fn statfs(path: &Path) -> io::Result<FsStats> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: c is a valid C string; v is written by statvfs before it is read.
        let v = unsafe {
            let mut v: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(c.as_ptr(), &mut v) != 0 {
                return Err(io::Error::last_os_error());
            }
            v
        };
        let mut st_flags = 0;
        let f = v.f_flag as u64;
        if f & libc::ST_RDONLY as u64 != 0 {
            st_flags |= flags::RDONLY;
        }
        if f & libc::ST_NOSUID as u64 != 0 {
            st_flags |= flags::NOSUID;
        }
        Ok(FsStats {
            fs_type: type_of(&c),
            bsize: v.f_bsize as u64,
            frsize: if v.f_frsize > 0 {
                v.f_frsize as u64
            } else {
                v.f_bsize as u64
            },
            blocks: v.f_blocks as u64,
            bfree: v.f_bfree as u64,
            bavail: v.f_bavail as u64,
            files: v.f_files as u64,
            ffree: v.f_ffree as u64,
            fsid: std::fs::metadata(path)?.dev() as u64,
            namemax: if v.f_namemax > 0 {
                v.f_namemax as u64
            } else {
                DEFAULT_NAMEMAX
            },
            flags: st_flags,
        })
    }

    /// The type from `statfs`'s `f_fstypename` (macOS and the BSDs).
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    fn type_of(c: &CString) -> u64 {
        // SAFETY: c is a valid C string; s is written by statfs before it is read,
        // and f_fstypename is NUL-terminated.
        unsafe {
            let mut s: libc::statfs = std::mem::zeroed();
            if libc::statfs(c.as_ptr(), &mut s) != 0 {
                return fs_type::UNKNOWN;
            }
            let name = CStr::from_ptr(s.f_fstypename.as_ptr());
            fs_type::from_name(&name.to_string_lossy())
        }
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    fn type_of(_c: &CString) -> u64 {
        fs_type::UNKNOWN
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::fs_stats::fs_type;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDiskFreeSpaceW, GetVolumeInformationW, GetVolumePathNameW,
    };

    /// winnt.h: the volume is read-only.
    const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    pub fn statfs(path: &Path) -> io::Result<FsStats> {
        let p = wide(path);
        // The volume root, e.g. C:\ , for the per-volume calls.
        let mut root = vec![0u16; 1024];
        // SAFETY: p is NUL-terminated; root has the length passed.
        if unsafe { GetVolumePathNameW(p.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
        // SAFETY: p is NUL-terminated; the out pointers are valid u64s.
        if unsafe { GetDiskFreeSpaceExW(p.as_ptr(), &mut avail, &mut total, &mut free) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let (mut spc, mut bps, mut nfree, mut ntotal) = (0u32, 0u32, 0u32, 0u32);
        // SAFETY: root is NUL-terminated; the out pointers are valid u32s.
        let cluster = if unsafe {
            GetDiskFreeSpaceW(root.as_ptr(), &mut spc, &mut bps, &mut nfree, &mut ntotal)
        } != 0
            && spc > 0
            && bps > 0
        {
            spc as u64 * bps as u64
        } else {
            4096
        };
        let (mut serial, mut maxlen, mut fsflags) = (0u32, 0u32, 0u32);
        let mut name = vec![0u16; 64];
        // SAFETY: root is NUL-terminated; name has the length passed; the out
        // pointers are valid u32s.
        let have_info = unsafe {
            GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                &mut serial,
                &mut maxlen,
                &mut fsflags,
                name.as_mut_ptr(),
                name.len() as u32,
            )
        } != 0;
        let fs_name = if have_info {
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            std::ffi::OsString::from_wide(&name[..end])
                .to_string_lossy()
                .into_owned()
        } else {
            String::new()
        };
        Ok(FsStats {
            fs_type: fs_type::from_name(&fs_name),
            bsize: cluster,
            frsize: cluster,
            blocks: total / cluster,
            bfree: free / cluster,
            bavail: avail / cluster,
            files: 0,
            ffree: 0,
            fsid: serial as u64,
            namemax: if maxlen > 0 {
                maxlen as u64
            } else {
                DEFAULT_NAMEMAX
            },
            flags: if fsflags & FILE_READ_ONLY_VOLUME != 0 {
                flags::RDONLY
            } else {
                0
            },
        })
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;

    pub fn statfs(_path: &Path) -> io::Result<FsStats> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_directory_reports_real_blocks() {
        let dir = std::env::temp_dir();
        let s = host_statfs(&dir).unwrap();
        assert!(s.blocks > 0, "{s:?}");
        assert!(s.bavail <= s.blocks && s.bfree <= s.blocks, "{s:?}");
        assert!(s.bsize > 0 && s.frsize > 0, "{s:?}");
        assert!(s.namemax > 0, "{s:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_type_matches_the_host_statfs_magic() {
        // /proc is procfs on every Linux host.
        let s = host_statfs(Path::new("/proc")).unwrap();
        assert_eq!(s.fs_type, crate::fs_stats::fs_type::PROC);
    }

    #[test]
    fn a_missing_path_is_an_error() {
        let p = std::env::temp_dir().join("wasmer-statfs-no-such-dir/x");
        assert!(host_statfs(&p).is_err());
    }
}
