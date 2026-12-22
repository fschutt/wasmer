//! Host paths that stay inside of a volume.
//!
//! A path of a guest is joined to the folder of its volume and handed to the host.
//! A link in the volume that leads out of it must not be followed on the way, and a
//! look at the path beforehand does not help: another thread of the guest can put
//! such a link there between the look and the call. So on Linux the kernel is told
//! to stay below the folder (`openat2` with `RESOLVE_BENEATH`), and the call then
//! goes to what was opened, by its name in `/proc/self/fd`.
//!
//! [`Volume::entry`] is the place of a name in its folder: for calls on the name
//! itself, which do not follow a link that stands there (lstat, rename, unlink,
//! mkdir, link, symlink, readlink). [`Volume::target`] is what the path leads to.
//!
//! Elsewhere, and on a Linux without `openat2` (before 5.6), the joined path is used
//! as it is, and [`Volume::is_confined`] says so: no links are made there.

use std::{
    fs, io,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// The folder of a volume.
#[derive(Debug, Clone)]
pub(crate) struct Volume {
    root: PathBuf,
    /// The folder, open. `None`: the host cannot be told to stay below it, or there
    /// is nothing to stay below (the volume is `/`, or a single file).
    #[cfg(target_os = "linux")]
    folder: Option<Arc<OwnedFd>>,
}

/// A path for a call of the host, valid for as long as this lives.
#[derive(Debug)]
pub(crate) struct Place {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    _open: Option<OwnedFd>,
}

impl Deref for Place {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for Place {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Place {
    fn plain(path: PathBuf) -> Place {
        Place {
            path,
            #[cfg(target_os = "linux")]
            _open: None,
        }
    }
}

impl Volume {
    /// `root` is a canonical path.
    pub(crate) fn new(root: &Path) -> Volume {
        Volume {
            root: root.to_owned(),
            #[cfg(target_os = "linux")]
            folder: linux::folder_of(root).map(Arc::new),
        }
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Whether no call can leave the volume, whatever links stand in it.
    pub(crate) fn is_confined(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.folder.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// The place of the last name of `path` (relative to the volume) in its folder.
    pub(crate) fn entry(&self, path: &Path) -> io::Result<Place> {
        #[cfg(target_os = "linux")]
        if let (Some(folder), Some(name)) = (&self.folder, path.file_name()) {
            let parent = linux::open_below(
                folder,
                path.parent().unwrap_or(Path::new("")),
                libc::O_PATH | libc::O_DIRECTORY,
                0,
            )?;
            return Ok(Place {
                path: linux::path_of(&parent).join(name),
                _open: Some(parent),
            });
        }
        Ok(Place::plain(self.root.join(path)))
    }

    /// The place that `path` leads to, over links that stay in the volume.
    pub(crate) fn target(&self, path: &Path) -> io::Result<Place> {
        #[cfg(target_os = "linux")]
        if let (Some(folder), Some(_)) = (&self.folder, path.file_name()) {
            let open = linux::open_below(folder, path, libc::O_PATH, 0)?;
            return Ok(Place {
                path: linux::path_of(&open),
                _open: Some(open),
            });
        }
        Ok(Place::plain(self.root.join(path)))
    }

    /// Opens the file at `path`. `flags` say the same as `options`, for `openat2`.
    pub(crate) fn open(
        &self,
        path: &Path,
        options: &fs::OpenOptions,
        flags: i32,
        mode: u32,
    ) -> io::Result<fs::File> {
        #[cfg(target_os = "linux")]
        if let (Some(folder), Some(_)) = (&self.folder, path.file_name()) {
            // the kernel takes a mode only for a file that may be made
            let mode = if flags & libc::O_CREAT == 0 { 0 } else { mode };
            return linux::open_below(folder, path, flags, mode).map(fs::File::from);
        }
        let _ = (flags, mode);
        options.open(self.root.join(path))
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    /// `struct open_how` of `openat2(2)`.
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    const RESOLVE_BENEATH: u64 = 0x08;

    /// The open folder of a volume, when calls can be kept below it.
    pub(super) fn folder_of(root: &Path) -> Option<OwnedFd> {
        if root == Path::new("/") || !root.is_dir() {
            return None;
        }
        let name = CString::new(root.as_os_str().as_bytes()).ok()?;
        // SAFETY: `name` is a C string for the length of the call.
        let fd = unsafe {
            libc::open(
                name.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: the call gave a new descriptor, which belongs to nobody else.
        let folder = unsafe { OwnedFd::from_raw_fd(fd) };
        // the kernel has openat2, and /proc leads to the folder
        let same = open_below(&folder, Path::new(""), libc::O_PATH | libc::O_DIRECTORY, 0)
            .is_ok_and(|again| path_of(&again).is_dir());
        same.then_some(folder)
    }

    /// The name of an open file in `/proc`. The kernel goes to the file itself there,
    /// whatever has its path by now.
    pub(super) fn path_of(open: &OwnedFd) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", open.as_raw_fd()))
    }

    pub(super) fn open_below(
        folder: &OwnedFd,
        path: &Path,
        flags: i32,
        mode: u32,
    ) -> io::Result<OwnedFd> {
        let path = if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        };
        let name = CString::new(path.as_os_str().as_bytes())?;
        let how = OpenHow {
            flags: (flags | libc::O_CLOEXEC) as u64,
            mode: u64::from(mode),
            resolve: RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS,
        };
        // EAGAIN: something was moved while the kernel looked at the path. A guest that
        // moves things all the time does not keep the engine here for ever.
        const TRIES: u32 = 128;
        for tried in 1.. {
            // SAFETY: `name` and `how` live for the length of the call, and the size
            // is that of `how`.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    folder.as_raw_fd(),
                    name.as_ptr(),
                    &how as *const OpenHow,
                    std::mem::size_of::<OpenHow>(),
                )
            };
            if fd >= 0 {
                // SAFETY: the call gave a new descriptor, which belongs to nobody else.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) });
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR | libc::EAGAIN) if tried < TRIES => {}
                // a link that leads out of the volume: there is nothing for a guest
                Some(libc::EXDEV) => return Err(io::ErrorKind::NotFound.into()),
                _ => return Err(error),
            }
        }
        unreachable!("every other end is a return")
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "host_place_test.rs"]
mod tests;
