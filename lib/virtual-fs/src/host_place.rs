//! The files of a volume: every call goes to a file below the folder of the volume.
//!
//! A path of a guest starts at the folder of its volume. A link in the volume that leads out of it must not be followed
//! on the way, and a look at the path beforehand does not help: another thread of the guest can put such a link there
//! between the look and the call.
//!
//! - **Linux** (5.6 and newer): the folder is open, and the kernel is told to stay below it (`openat2` with
//!   `RESOLVE_BENEATH`). What has to be opened is opened this way. What works on a name (`mkdirat`, `renameat2`,
//!   `unlinkat`) gets the open folder that holds the name, and the name alone. Example: for `rename a/b/old c/new` the
//!   folders `a/b` and `c` are opened below the volume, then `old` in the first becomes `new` in the second. No call gets
//!   a path of the host.
//! - **macOS** can be told to follow no link at all (`O_NOFOLLOW_ANY`): the links that stay in the volume are read here
//!   then, and the call goes to what was found, by its number in `/.vol`.
//! - **Elsewhere**, on a Linux without `openat2`, for the volume `/` and for a single file the path is joined and used as
//!   it is, and [`Volume::is_confined`] says so: no links are made there.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::Arc,
};

use crate::{FsStats, ListedEntry, host_fs::listed_by_the_host, host_statfs::host_statfs};

#[cfg(target_os = "linux")]
use linux as kernel;
#[cfg(target_os = "macos")]
use macos as kernel;

/// The folder of a volume. Every `path` of its functions is relative to it, without `.` and `..`.
#[derive(Debug, Clone)]
pub(crate) enum Volume {
    /// An open folder, which no call can leave.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Folder {
        open: Arc<OwnedFd>,
        /// Where it was opened. `None`: whoever started this program opened it, and only the open folder came here.
        root: Option<PathBuf>,
    },
    /// A path of the host. Each call gets it joined with its own.
    Path(PathBuf),
}

impl Volume {
    /// `root` is a canonical path.
    pub(crate) fn new(root: &Path) -> Volume {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(open) = kernel::folder_of(root) {
            return Volume::Folder {
                open: Arc::new(open),
                root: Some(root.to_owned()),
            };
        }
        Volume::Path(root.to_owned())
    }

    /// The volume of an open folder. An error when it is no folder, and on a system that cannot be told to stay below it.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn of_folder(open: OwnedFd) -> io::Result<Volume> {
        kernel::check(&open)?;
        Ok(Volume::Folder {
            open: Arc::new(open),
            root: None,
        })
    }

    /// The path of the volume on the host, where it is known.
    pub(crate) fn root(&self) -> Option<&Path> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { root, .. } => root.as_deref(),
            Volume::Path(root) => Some(root),
        }
    }

    /// Whether no call can leave the volume, whatever links stand in it.
    pub(crate) fn is_confined(&self) -> bool {
        !matches!(self, Volume::Path(_))
    }

    /// Opens the file at `path`. `flags` say the same as `options`, in the words of `open(2)`.
    pub(crate) fn open(
        &self,
        path: &Path,
        options: &fs::OpenOptions,
        flags: i32,
        mode: u32,
    ) -> io::Result<fs::File> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => {
                // the kernel takes a mode only for a file that may be made
                let mode = if flags & libc::O_CREAT == 0 { 0 } else { mode };
                kernel::open_below(open, path, flags, mode).map(fs::File::from)
            }
            Volume::Path(root) => {
                let _ = (flags, mode);
                options.open(root.join(path))
            }
        }
    }

    /// What `path` leads to (`stat`).
    pub(crate) fn stat(&self, path: &Path) -> io::Result<fs::Metadata> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::stat(open, path),
            Volume::Path(root) => fs::metadata(root.join(path)),
        }
    }

    /// What stands at `path`, also when that is a link (`lstat`).
    pub(crate) fn stat_itself(&self, path: &Path) -> io::Result<fs::Metadata> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::stat_itself(open, path),
            Volume::Path(root) => fs::symlink_metadata(root.join(path)),
        }
    }

    pub(crate) fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::read_link(open, path),
            Volume::Path(root) => fs::read_link(root.join(path)),
        }
    }

    #[cfg(unix)]
    pub(crate) fn create_link(&self, target: &Path, path: &Path) -> io::Result<()> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::create_link(open, target, path),
            Volume::Path(root) => std::os::unix::fs::symlink(target, root.join(path)),
        }
    }

    /// The umask of the process takes bits of `mode` away.
    pub(crate) fn create_folder(&self, path: &Path, mode: u32) -> io::Result<()> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::create_folder(open, path, mode),
            Volume::Path(root) => create_folder_at(&root.join(path), mode),
        }
    }

    pub(crate) fn remove_folder(&self, path: &Path) -> io::Result<()> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::remove_folder(open, path),
            Volume::Path(root) => fs::remove_dir(root.join(path)),
        }
    }

    pub(crate) fn remove_file(&self, path: &Path) -> io::Result<()> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::remove_file(open, path),
            Volume::Path(root) => fs::remove_file(root.join(path)),
        }
    }

    pub(crate) fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::rename(open, from, to),
            Volume::Path(root) => fs::rename(root.join(from), root.join(to)),
        }
    }

    /// Gives the file at `from` the second name `to`. A link at `from` gets the name itself.
    pub(crate) fn add_name(&self, from: &Path, to: &Path) -> io::Result<()> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::add_name(open, from, to),
            Volume::Path(root) => fs::hard_link(root.join(from), root.join(to)),
        }
    }

    /// The entries of the folder at `path`, in no order.
    pub(crate) fn list(&self, path: &Path) -> io::Result<Vec<ListedEntry>> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::list(open, path),
            Volume::Path(root) => listed_by_the_host(&root.join(path)),
        }
    }

    /// The numbers of the file system that holds `path`.
    pub(crate) fn statfs(&self, path: &Path) -> io::Result<FsStats> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Volume::Folder { open, .. } => kernel::statfs(open, path),
            Volume::Path(root) => host_statfs(&root.join(path)),
        }
    }
}

fn create_folder_at(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(mode).create(path)
    }
    #[cfg(not(unix))]
    {
        let _ = mode;
        fs::create_dir(path)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{
        ffi::{CStr, CString, OsStr, OsString},
        os::{
            fd::IntoRawFd,
            unix::{ffi::OsStrExt, ffi::OsStringExt, fs::MetadataExt},
        },
        ptr::NonNull,
    };

    use crate::{FileKey, FileType, host_fs::file_type_of, host_statfs::host_fstatfs};

    /// `struct open_how` of `openat2(2)`.
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    /// How a folder is opened only to go on from it
    const FOLDER: i32 = libc::O_PATH | libc::O_DIRECTORY;

    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    const RESOLVE_BENEATH: u64 = 0x08;

    /// The open folder of a volume, when calls can be kept below it.
    pub(super) fn folder_of(root: &Path) -> Option<OwnedFd> {
        if root == Path::new("/") || !root.is_dir() {
            return None;
        }
        let name = CString::new(root.as_os_str().as_bytes()).ok()?;
        // SAFETY: `name` is a C string for the length of the call.
        let fd = unsafe { libc::open(name.as_ptr(), FOLDER | libc::O_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        // SAFETY: the call gave a new descriptor, which belongs to nobody else.
        let folder = unsafe { OwnedFd::from_raw_fd(fd) };
        check(&folder).ok()?;
        Some(folder)
    }

    /// Whether this is a folder, and whether the kernel has `openat2`.
    pub(super) fn check(folder: &OwnedFd) -> io::Result<()> {
        open_below(folder, Path::new(""), FOLDER, 0).map(drop)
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

    /// The open folder that holds the last name of `path`, and this name. For the volume itself the name is `.`.
    fn last_of(folder: &OwnedFd, path: &Path) -> io::Result<(OwnedFd, CString)> {
        let parent = path.parent().unwrap_or(Path::new(""));
        let name = path.file_name().unwrap_or(OsStr::new("."));
        Ok((
            open_below(folder, parent, FOLDER, 0)?,
            CString::new(name.as_bytes())?,
        ))
    }

    /// The answer of a call that says 0 when it is done.
    fn done(answer: libc::c_long) -> io::Result<()> {
        if answer == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub(super) fn stat(folder: &OwnedFd, path: &Path) -> io::Result<fs::Metadata> {
        fs::File::from(open_below(folder, path, libc::O_PATH, 0)?).metadata()
    }

    pub(super) fn stat_itself(folder: &OwnedFd, path: &Path) -> io::Result<fs::Metadata> {
        let itself = libc::O_PATH | libc::O_NOFOLLOW;
        fs::File::from(open_below(folder, path, itself, 0)?).metadata()
    }

    pub(super) fn read_link(folder: &OwnedFd, path: &Path) -> io::Result<PathBuf> {
        let (parent, name) = last_of(folder, path)?;
        // the kernel has no longer targets than PATH_MAX, and none with its closing zero
        let mut target = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: `name` is a C string for the length of the call, and `target` has room for the length that is given.
        let length = unsafe {
            libc::readlinkat(
                parent.as_raw_fd(),
                name.as_ptr(),
                target.as_mut_ptr().cast(),
                target.len(),
            )
        };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }
        target.truncate(length as usize);
        Ok(OsString::from_vec(target).into())
    }

    pub(super) fn create_link(folder: &OwnedFd, target: &Path, path: &Path) -> io::Result<()> {
        let target = CString::new(target.as_os_str().as_bytes())?;
        let (parent, name) = last_of(folder, path)?;
        // SAFETY: both texts are C strings for the length of the call.
        let answer = unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) };
        done(answer.into())
    }

    pub(super) fn create_folder(folder: &OwnedFd, path: &Path, mode: u32) -> io::Result<()> {
        let (parent, name) = last_of(folder, path)?;
        // SAFETY: `name` is a C string for the length of the call.
        done(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), mode) }.into())
    }

    pub(super) fn remove_folder(folder: &OwnedFd, path: &Path) -> io::Result<()> {
        unlink(folder, path, libc::AT_REMOVEDIR)
    }

    pub(super) fn remove_file(folder: &OwnedFd, path: &Path) -> io::Result<()> {
        unlink(folder, path, 0)
    }

    fn unlink(folder: &OwnedFd, path: &Path, flags: i32) -> io::Result<()> {
        let (parent, name) = last_of(folder, path)?;
        // SAFETY: `name` is a C string for the length of the call.
        done(unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) }.into())
    }

    pub(super) fn rename(folder: &OwnedFd, from: &Path, to: &Path) -> io::Result<()> {
        let (from, old) = last_of(folder, from)?;
        let (to, new) = last_of(folder, to)?;
        let no_flags: libc::c_uint = 0;
        // SAFETY: both names are C strings for the length of the call.
        done(unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                from.as_raw_fd(),
                old.as_ptr(),
                to.as_raw_fd(),
                new.as_ptr(),
                no_flags,
            )
        })
    }

    pub(super) fn add_name(folder: &OwnedFd, from: &Path, to: &Path) -> io::Result<()> {
        let (from, old) = last_of(folder, from)?;
        let (to, new) = last_of(folder, to)?;
        // SAFETY: both names are C strings for the length of the call.
        let answer = unsafe {
            libc::linkat(
                from.as_raw_fd(),
                old.as_ptr(),
                to.as_raw_fd(),
                new.as_ptr(),
                0,
            )
        };
        done(answer.into())
    }

    pub(super) fn statfs(folder: &OwnedFd, path: &Path) -> io::Result<FsStats> {
        host_fstatfs(&open_below(folder, path, libc::O_PATH, 0)?.into())
    }

    /// An open folder whose entries are read. Closes itself.
    struct Entries(NonNull<libc::DIR>);

    impl Drop for Entries {
        fn drop(&mut self) {
            // SAFETY: the stream is open, and nobody uses it after this.
            unsafe { libc::closedir(self.0.as_ptr()) };
        }
    }

    impl Entries {
        fn of(folder: OwnedFd) -> io::Result<Entries> {
            // SAFETY: the descriptor is open. The stream owns it from here on when the call works.
            let stream = unsafe { libc::fdopendir(folder.as_raw_fd()) };
            let stream = NonNull::new(stream).ok_or_else(io::Error::last_os_error)?;
            let _ = folder.into_raw_fd();
            Ok(Entries(stream))
        }

        /// The next entry: its name, its number and its type as `d_type` has it.
        fn next(&mut self) -> io::Result<Option<(OsString, u64, u8)>> {
            // The end and an error both have no entry, and only an error sets the number.
            // SAFETY: the number of the last error belongs to this thread.
            unsafe { *libc::__errno_location() = 0 };
            // SAFETY: the stream is open, and no other thread has it.
            let entry = unsafe { libc::readdir64(self.0.as_ptr()) };
            if entry.is_null() {
                let error = io::Error::last_os_error();
                return match error.raw_os_error() {
                    Some(0) => Ok(None),
                    _ => Err(error),
                };
            }
            // SAFETY: the entry is good until the next call. It can be shorter than its type, so only its fields are
            // looked at, and the name ends with a zero.
            unsafe {
                let name = CStr::from_ptr((&raw const (*entry).d_name).cast());
                let name = OsStr::from_bytes(name.to_bytes()).to_owned();
                Ok(Some((name, (*entry).d_ino, (*entry).d_type)))
            }
        }
    }

    pub(super) fn list(folder: &OwnedFd, path: &Path) -> io::Result<Vec<ListedEntry>> {
        let to_read = libc::O_RDONLY | libc::O_DIRECTORY;
        let open = fs::File::from(open_below(folder, path, to_read, 0)?);
        let device = open.metadata()?.dev();
        let mut entries = Entries::of(open.into())?;
        let mut listed = Vec::new();
        while let Some((name, inode, kind)) = entries.next()? {
            if name == "." || name == ".." {
                continue;
            }
            let file_type = match type_of(kind) {
                Some(known) => known,
                // a file system that keeps no types with its names
                None => match stat_itself(folder, &path.join(&name)) {
                    Ok(entry) => file_type_of(entry.file_type()),
                    // removed since
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                },
            };
            listed.push(ListedEntry {
                name,
                file_type,
                file_id: Some(FileKey::host(device, inode).number()),
            });
        }
        Ok(listed)
    }

    fn type_of(kind: u8) -> Option<FileType> {
        let mut file_type = FileType::default();
        let is = match kind {
            libc::DT_DIR => &mut file_type.dir,
            libc::DT_REG => &mut file_type.file,
            libc::DT_LNK => &mut file_type.symlink,
            libc::DT_CHR => &mut file_type.char_device,
            libc::DT_BLK => &mut file_type.block_device,
            libc::DT_SOCK => &mut file_type.socket,
            libc::DT_FIFO => &mut file_type.fifo,
            _ => return None,
        };
        *is = true;
        Some(file_type)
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
    const FOLDER: i32 = 0x4000_0000 | libc::O_DIRECTORY;
    /// How many links lead to a file at most, as in the kernel (`MAXSYMLINKS`)
    const MOST_LINKS: usize = 32;

    /// The open folder of a volume, when calls can be kept below it.
    pub(super) fn folder_of(root: &Path) -> Option<OwnedFd> {
        if root == Path::new("/") || !root.is_dir() {
            return None;
        }
        // `root` is canonical: no link leads to it
        let folder = open_at(libc::AT_FDCWD, root, FOLDER, 0).ok()?;
        check(&folder).ok()?;
        Some(folder)
    }

    /// Whether this is a folder, on a file system that knows its files by their numbers.
    pub(super) fn check(folder: &OwnedFd) -> io::Result<()> {
        if fs::metadata(path_of(folder)?)?.is_dir() {
            Ok(())
        } else {
            Err(io::ErrorKind::NotADirectory.into())
        }
    }

    /// A path for a call of the host, valid for as long as this lives.
    struct Place {
        path: PathBuf,
        _open: Option<OwnedFd>,
    }

    impl AsRef<Path> for Place {
        fn as_ref(&self) -> &Path {
            &self.path
        }
    }

    /// The place of the last name of `path` in its folder, for a call that follows no link there.
    fn entry(folder: &OwnedFd, path: &Path) -> io::Result<Place> {
        let parent = path.parent().unwrap_or(Path::new(""));
        let parent = open_below(folder, parent, FOLDER, 0)?;
        let place = path_of(&parent)?;
        Ok(Place {
            path: match path.file_name() {
                Some(name) => place.join(name),
                None => place,
            },
            _open: Some(parent),
        })
    }

    /// The name of an open file in `/.vol`. The kernel goes to the file itself there,
    /// whatever has its path by now.
    fn path_of(open: &OwnedFd) -> io::Result<PathBuf> {
        let stat = fs::File::from(open.try_clone()?).metadata()?;
        Ok(by_number(stat.dev(), stat.ino()))
    }

    fn by_number(device: u64, inode: u64) -> PathBuf {
        format!("/.vol/{device}/{inode}").into()
    }

    /// The place that `path` leads to, over links that stay in the volume.
    fn target(folder: &OwnedFd, path: &Path) -> io::Result<Place> {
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

    pub(super) fn stat(folder: &OwnedFd, path: &Path) -> io::Result<fs::Metadata> {
        fs::metadata(target(folder, path)?)
    }

    pub(super) fn stat_itself(folder: &OwnedFd, path: &Path) -> io::Result<fs::Metadata> {
        fs::symlink_metadata(entry(folder, path)?)
    }

    pub(super) fn read_link(folder: &OwnedFd, path: &Path) -> io::Result<PathBuf> {
        fs::read_link(entry(folder, path)?)
    }

    pub(super) fn create_link(folder: &OwnedFd, target: &Path, path: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, entry(folder, path)?)
    }

    pub(super) fn create_folder(folder: &OwnedFd, path: &Path, mode: u32) -> io::Result<()> {
        create_folder_at(entry(folder, path)?.as_ref(), mode)
    }

    pub(super) fn remove_folder(folder: &OwnedFd, path: &Path) -> io::Result<()> {
        fs::remove_dir(entry(folder, path)?)
    }

    pub(super) fn remove_file(folder: &OwnedFd, path: &Path) -> io::Result<()> {
        fs::remove_file(entry(folder, path)?)
    }

    pub(super) fn rename(folder: &OwnedFd, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(entry(folder, from)?, entry(folder, to)?)
    }

    pub(super) fn add_name(folder: &OwnedFd, from: &Path, to: &Path) -> io::Result<()> {
        fs::hard_link(entry(folder, from)?, entry(folder, to)?)
    }

    pub(super) fn list(folder: &OwnedFd, path: &Path) -> io::Result<Vec<ListedEntry>> {
        listed_by_the_host(target(folder, path)?.as_ref())
    }

    pub(super) fn statfs(folder: &OwnedFd, path: &Path) -> io::Result<FsStats> {
        host_statfs(target(folder, path)?.as_ref())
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
