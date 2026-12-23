//! Host paths that stay inside of a volume.
//!
//! A path of a guest is joined to the folder of its volume and handed to the host.
//! A link in the volume that leads out of it must not be followed on the way, and a
//! look at the path beforehand does not help: another thread of the guest can put
//! such a link there between the look and the call. So on Linux the kernel is told
//! to stay below the folder (`openat2` with `RESOLVE_BENEATH`), and the call then
//! goes to what was opened, by its name in `/proc/self/fd`. macOS can be told to follow
//! no link at all (`O_NOFOLLOW_ANY`): the links that stay in the volume are read here
//! then, and the call goes to what was found, by its number in `/.vol`.
//!
//! [`Volume::entry`] is the place of a name in its folder: for calls on the name
//! itself, which do not follow a link that stands there (lstat, rename, unlink,
//! mkdir, link, symlink, readlink). [`Volume::target`] is what the path leads to.
//!
//! Elsewhere, on a Linux without `openat2` (before 5.6) and on a volume that `/.vol` does
//! not know, the joined path is used as it is, and [`Volume::is_confined`] says so: no
//! links are made there.

use std::{
    fs, io,
    ops::Deref,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

#[cfg(target_os = "linux")]
use linux as kernel;
#[cfg(target_os = "macos")]
use macos as kernel;

/// The folder of a volume.
#[derive(Debug, Clone)]
pub(crate) struct Volume {
    root: PathBuf,
    /// The folder, open. `None`: the host cannot be told to stay below it, or there
    /// is nothing to stay below (the volume is `/`, or a single file).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    folder: Option<Arc<OwnedFd>>,
}

/// A path that leads to the file behind `open`, whatever has its name by now.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn path_of_open(open: &fs::File) -> io::Result<PathBuf> {
    kernel::path_of(open)
}

/// A path for a call of the host, valid for as long as this lives.
#[derive(Debug)]
pub(crate) struct Place {
    path: PathBuf,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            _open: None,
        }
    }
}

impl Volume {
    /// `root` is a canonical path.
    pub(crate) fn new(root: &Path) -> Volume {
        Volume {
            root: root.to_owned(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            folder: kernel::folder_of(root).map(Arc::new),
        }
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Whether no call can leave the volume, whatever links stand in it.
    pub(crate) fn is_confined(&self) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            self.folder.is_some()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            false
        }
    }

    /// The place of the last name of `path` (relative to the volume) in its folder.
    pub(crate) fn entry(&self, path: &Path) -> io::Result<Place> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let (Some(folder), Some(name)) = (&self.folder, path.file_name()) {
            let parent = path.parent().unwrap_or(Path::new(""));
            let parent = kernel::open_below(folder, parent, kernel::FOLDER, 0)?;
            return Ok(Place {
                path: kernel::path_of(&parent)?.join(name),
                _open: Some(parent),
            });
        }
        Ok(Place::plain(self.root.join(path)))
    }

    /// The place that `path` leads to, over links that stay in the volume.
    pub(crate) fn target(&self, path: &Path) -> io::Result<Place> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let (Some(folder), Some(_)) = (&self.folder, path.file_name()) {
            return kernel::target(folder, path);
        }
        Ok(Place::plain(self.root.join(path)))
    }

    /// What `path` leads to, over links that stay in the volume.
    pub(crate) fn metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        #[cfg(target_os = "linux")]
        if let (Some(folder), Some(_)) = (&self.folder, path.file_name()) {
            return kernel::metadata(folder, path, 0);
        }
        fs::metadata(self.target(path)?)
    }

    /// What has the last name of `path`, itself when it is a link.
    pub(crate) fn symlink_metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        #[cfg(target_os = "linux")]
        if let (Some(folder), Some(_)) = (&self.folder, path.file_name()) {
            return kernel::metadata(folder, path, libc::O_NOFOLLOW);
        }
        fs::symlink_metadata(self.entry(path)?)
    }

    /// Opens the file at `path`. `flags` say the same as `options`, for `openat2`.
    pub(crate) fn open(
        &self,
        path: &Path,
        options: &fs::OpenOptions,
        flags: i32,
        mode: u32,
    ) -> io::Result<fs::File> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let (Some(folder), Some(_)) = (&self.folder, path.file_name()) {
            // the kernel takes a mode only for a file that may be made
            let mode = if flags & libc::O_CREAT == 0 { 0 } else { mode };
            return kernel::open_below(folder, path, flags, mode).map(fs::File::from);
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

    /// How a folder is opened only to go on from it
    pub(super) const FOLDER: i32 = libc::O_PATH | libc::O_DIRECTORY;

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
        // (its name is good only while it is open)
        let same = open_below(&folder, Path::new(""), FOLDER, 0)
            .is_ok_and(|again| path_of(&again).is_ok_and(|path| path.is_dir()));
        same.then_some(folder)
    }

    /// The name of an open file in `/proc`. The kernel goes to the file itself there,
    /// whatever has its path by now.
    pub(super) fn path_of(open: &impl AsFd) -> io::Result<PathBuf> {
        Ok(format!("/proc/self/fd/{}", open.as_fd().as_raw_fd()).into())
    }

    /// The kernel looks for `path` once, and what it found answers: nothing is asked
    /// by a name in `/proc`, and where nothing is, the first call says so.
    pub(super) fn metadata(folder: &OwnedFd, path: &Path, flags: i32) -> io::Result<fs::Metadata> {
        fs::File::from(open_below(folder, path, libc::O_PATH | flags, 0)?).metadata()
    }

    pub(super) fn target(folder: &OwnedFd, path: &Path) -> io::Result<Place> {
        let open = open_below(folder, path, libc::O_PATH, 0)?;
        Ok(Place {
            path: path_of(&open)?,
            _open: Some(open),
        })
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

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::{
        ffi::{CStr, CString, OsStr, OsString},
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
        path::Component,
    };

    /// No link is followed, neither at the end of the path nor on the way.
    const O_NOFOLLOW_ANY: i32 = 0x2000_0000;
    /// `O_SEARCH`: how a folder is opened only to go on from it, also one that cannot
    /// be read.
    pub(super) const FOLDER: i32 = 0x4000_0000 | libc::O_DIRECTORY;
    /// How many links lead to a file at most, as in the kernel (`MAXSYMLINKS`)
    const MOST_LINKS: usize = 32;

    /// The open folder of a volume, when calls can be kept below it.
    pub(super) fn folder_of(root: &Path) -> Option<OwnedFd> {
        if root == Path::new("/") || !root.is_dir() {
            return None;
        }
        // `root` is canonical: no link leads to it
        let folder = open_at(libc::AT_FDCWD, root, FOLDER, 0).ok()?;
        // the file system knows its files by their numbers
        path_of(&folder)
            .is_ok_and(|path| path.is_dir())
            .then_some(folder)
    }

    /// The name of an open file in `/.vol`. The kernel goes to the file itself there,
    /// whatever has its path by now.
    pub(super) fn path_of(open: &impl AsFd) -> io::Result<PathBuf> {
        let stat = fs::File::from(open.as_fd().try_clone_to_owned()?).metadata()?;
        Ok(by_number(stat.dev(), stat.ino()))
    }

    fn by_number(device: u64, inode: u64) -> PathBuf {
        format!("/.vol/{device}/{inode}").into()
    }

    pub(super) fn target(folder: &OwnedFd, path: &Path) -> io::Result<Place> {
        let (parent, name) = last_of(folder, path, true)?;
        let Some(name) = name else {
            return Ok(Place {
                path: path_of(&parent)?,
                _open: Some(parent),
            });
        };
        let stat = stat_at(&parent, &name)?;
        if stat.st_mode & libc::S_IFMT == libc::S_IFLNK {
            // somebody put it there since the look
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(Place {
            path: by_number(stat.st_dev as u64, stat.st_ino),
            _open: None,
        })
    }

    pub(super) fn open_below(
        folder: &OwnedFd,
        path: &Path,
        flags: i32,
        mode: u32,
    ) -> io::Result<OwnedFd> {
        let direct = open_at(folder.as_raw_fd(), dot(path), flags, mode);
        match direct {
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {}
            _ => return direct,
        }
        // There is a link. With O_EXCL one at the end is a name that is taken.
        let (parent, name) = last_of(folder, path, flags & libc::O_EXCL == 0)?;
        let name = name.as_deref().unwrap_or(OsStr::new("."));
        open_at(parent.as_raw_fd(), Path::new(name), flags, mode)
    }

    /// The folder that holds what `path` leads to, and the name there (`None`: it is the
    /// folder itself). The links on the way are followed one by one from open folders,
    /// and one that leads out of the volume leads nowhere.
    fn last_of(
        folder: &OwnedFd,
        path: &Path,
        follow_last: bool,
    ) -> io::Result<(OwnedFd, Option<OsString>)> {
        let mut todo: Vec<OsString> = names(path)?;
        todo.reverse();
        let mut way = vec![open_at(folder.as_raw_fd(), Path::new("."), FOLDER, 0)?];
        let mut links = 0;
        while let Some(name) = todo.pop() {
            if name == ".." {
                way.pop();
                if way.is_empty() {
                    return Err(io::ErrorKind::NotFound.into());
                }
                continue;
            }
            let here = way.last().expect("the volume is never popped");
            let is_last = todo.is_empty();
            let stat = match stat_at(here, &name) {
                // the caller may want to make it
                Err(error) if is_last && error.kind() == io::ErrorKind::NotFound => None,
                stat => Some(stat?),
            };
            let kind = stat.map(|stat| stat.st_mode & libc::S_IFMT);
            if kind == Some(libc::S_IFLNK) && (follow_last || !is_last) {
                links += 1;
                if links > MOST_LINKS {
                    return Err(io::Error::from_raw_os_error(libc::ELOOP));
                }
                let mut target = names(&read_link_at(here, &name)?)?;
                target.reverse();
                todo.append(&mut target);
            } else if is_last {
                let here = way.pop().expect("the volume is never popped");
                return Ok((here, Some(name)));
            } else {
                let next = open_at(here.as_raw_fd(), Path::new(&name), FOLDER, 0)?;
                way.push(next);
            }
        }
        Ok((way.pop().expect("the volume is never popped"), None))
    }

    /// The names of a path in a volume. An absolute target of a link is outside of it.
    fn names(path: &Path) -> io::Result<Vec<OsString>> {
        path.components()
            .filter(|part| *part != Component::CurDir)
            .map(|part| match part {
                Component::Normal(_) | Component::ParentDir => Ok(part.as_os_str().to_owned()),
                _ => Err(io::ErrorKind::NotFound.into()),
            })
            .collect()
    }

    fn dot(path: &Path) -> &Path {
        if path.as_os_str().is_empty() {
            Path::new(".")
        } else {
            path
        }
    }

    fn open_at(folder: i32, path: &Path, flags: i32, mode: u32) -> io::Result<OwnedFd> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        let flags = flags | O_NOFOLLOW_ANY | libc::O_CLOEXEC;
        loop {
            // SAFETY: `name` is a C string for the length of the call.
            let fd = unsafe { libc::openat(folder, name.as_ptr(), flags, mode) };
            if fd >= 0 {
                // SAFETY: the call gave a new descriptor, which belongs to nobody else.
                return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// `name` in the open folder, itself when it is a link.
    fn stat_at(folder: &OwnedFd, name: &OsStr) -> io::Result<libc::stat> {
        let name = CString::new(name.as_bytes())?;
        // SAFETY: `stat` is plain numbers and is read only when the call has filled it;
        // `name` is a C string for the length of the call.
        unsafe {
            let mut stat: libc::stat = std::mem::zeroed();
            let flags = libc::AT_SYMLINK_NOFOLLOW;
            if libc::fstatat(folder.as_raw_fd(), name.as_ptr(), &mut stat, flags) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(stat)
        }
    }

    fn read_link_at(folder: &OwnedFd, name: &OsStr) -> io::Result<PathBuf> {
        let name = CString::new(name.as_bytes())?;
        let mut target = [0u8; libc::PATH_MAX as usize + 1];
        // SAFETY: `target` has room for one byte more than the length that is given.
        let len = unsafe {
            libc::readlinkat(
                folder.as_raw_fd(),
                name.as_ptr(),
                target.as_mut_ptr().cast(),
                target.len() - 1,
            )
        };
        if len < 0 {
            return Err(io::Error::last_os_error());
        }
        let target = CStr::from_bytes_until_nul(&target).expect("the last byte is zero");
        Ok(OsStr::from_bytes(target.to_bytes()).into())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "host_place_test.rs"]
mod tests;
