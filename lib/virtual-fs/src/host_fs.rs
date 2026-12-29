#[cfg(unix)]
use crate::host_notes::OWNER_READS;
use crate::host_notes::{Notes, names_of};
use crate::host_place::Volume;
use crate::{
    DirEntry, FileKey, FileType, FsError, ListedEntry, Metadata, OpenOptions, OpenOptionsConfig,
    Owner, ReadDir, Result, VirtualFile,
};
use bytes::{Buf, Bytes};
use filetime::FileTime;
use futures::future::BoxFuture;
use std::convert::TryInto;
use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::fs as tfs;
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};
use tokio::runtime::Handle;

#[derive(Debug, Clone)]
pub struct FileSystem {
    handle: Handle,
    volume: Arc<Volume>,
    /// What the guest set and the host does not hold. Clones share it.
    notes: Arc<Notes>,
}

#[allow(dead_code)]
fn default_handle() -> Handle {
    Handle::current()
}

pub fn canonicalize(path: &Path) -> Result<PathBuf> {
    if !path.exists() {
        return Err(FsError::InvalidInput);
    }
    dunce::canonicalize(path).map_err(Into::into)
}

// Copied from cargo
// https://github.com/rust-lang/cargo/blob/fede83ccf973457de319ba6fa0e36ead454d2e20/src/cargo/util/paths.rs#L61
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut components = path.components().peekable();
    let mut ret = if let Some(c @ Component::Prefix(..)) = components.peek().cloned() {
        components.next();
        PathBuf::from(c.as_os_str())
    } else {
        PathBuf::new()
    };

    for component in components {
        match component {
            Component::Prefix(..) => unreachable!(),
            Component::RootDir => {
                ret.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                ret.pop();
            }
            Component::Normal(c) => {
                ret.push(c);
            }
        }
    }
    ret
}

/// The target of the link at `link` (relative to the volume). A link made on the host
/// can name a place in the volume by its host path, which a guest does not know: it
/// becomes the way there from the link. Every other target stays as it is written, and an
/// absolute one is a path of the guest.
fn guest_target(root: Option<&Path>, link: &Path, target: PathBuf) -> PathBuf {
    let Some(root) = root.filter(|root| *root != Path::new("/") && target.is_absolute()) else {
        return target;
    };
    let inside = target.strip_prefix(root).ok().map(Path::to_owned);
    let inside = inside.or_else(|| {
        let canonical = canonicalize(&target).ok()?;
        canonical.strip_prefix(root).ok().map(Path::to_owned)
    });
    let Some(inside) = inside else {
        return target;
    };
    let up = link
        .parent()
        .map_or(0, |folder| folder.components().count());
    let way: PathBuf = std::iter::repeat_n(Component::ParentDir, up)
        .chain(inside.components())
        .collect();
    if way.as_os_str().is_empty() {
        PathBuf::from(".")
    } else if std::path::MAIN_SEPARATOR == '\\' {
        PathBuf::from(way.to_string_lossy().replace('\\', "/"))
    } else {
        way
    }
}

impl FileSystem {
    pub fn new(handle: Handle, root: impl Into<PathBuf>) -> Result<Self> {
        let root = canonicalize(&root.into())?;

        Ok(FileSystem {
            handle,
            volume: Arc::new(Volume::new(&root)),
            notes: Default::default(),
        })
    }

    /// The files below a folder that is open already, for example one that another program opened for this one. Its path
    /// stays unknown here.
    ///
    /// # Errors
    ///
    /// When it is no folder, and on a system that cannot keep a guest below it (Linux before 5.6).
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn of_folder(handle: Handle, folder: std::os::fd::OwnedFd) -> io::Result<Self> {
        Ok(FileSystem {
            handle,
            volume: Arc::new(Volume::of_folder(folder)?),
            notes: Default::default(),
        })
    }

    /// `path` of the guest, relative to the volume.
    fn relative(&self, path: &Path) -> Result<PathBuf> {
        let path = normalize_path(path);

        if matches!(path.components().next(), Some(Component::Prefix(..))) {
            return Err(FsError::InvalidInput);
        }

        if let Some(root) = self.volume.root()
            && root != Path::new("/")
            && path.starts_with(root)
        {
            return Err(FsError::InvalidInput);
        }

        Ok(path.strip_prefix("/").unwrap_or(&path).to_owned())
    }

    /// [`Self::relative`] of anything but the volume itself, which is not moved or removed.
    fn below_root(&self, path: &Path) -> Result<PathBuf> {
        let path = self.relative(path)?;
        if path.as_os_str().is_empty() {
            return Err(FsError::BaseNotDirectory);
        }
        Ok(path)
    }

    /// The file at `path`, open for reading, as a file of the host.
    pub fn open_host_file(&self, path: &Path) -> io::Result<fs::File> {
        #[cfg(unix)]
        let flags = libc::O_RDONLY;
        #[cfg(not(unix))]
        let flags = 0;
        let path = self.relative(path)?;
        self.volume
            .open(&path, fs::OpenOptions::new().read(true), flags, 0)
    }

    /// Opens the file or folder at `path` for a change of its mode or its times. The change then goes to what was opened,
    /// whatever has the path by now.
    #[cfg(unix)]
    fn open_to_change(&self, path: &Path) -> Result<fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        // a FIFO is opened at once, and a terminal does not become the one of the engine
        const AT_ONCE: i32 = libc::O_NONBLOCK | libc::O_NOCTTY;

        let path = self.relative(path)?;
        let mut options = fs::OpenOptions::new();
        options.custom_flags(AT_ONCE);
        let read = self.volume.open(
            &path,
            options.clone().read(true),
            libc::O_RDONLY | AT_ONCE,
            0,
        );
        match read {
            // a file from outside with a mode like 0200
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => self
                .volume
                .open(&path, options.write(true), libc::O_WRONLY | AT_ONCE, 0)
                .map_err(|_| error.into()),
            opened => Ok(opened?),
        }
    }

    /// Opens the folder at `path`, relative to the volume.
    #[cfg(unix)]
    fn open_folder(&self, path: &Path) -> io::Result<fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = fs::OpenOptions::new();
        options.read(true).custom_flags(libc::O_DIRECTORY);
        self.volume
            .open(path, &options, libc::O_RDONLY | libc::O_DIRECTORY, 0)
    }

    /// Refuses a file or folder that the guest has closed for reading. `path` is relative to the volume.
    fn check_readable(&self, path: &Path) -> Result<()> {
        if !self.notes.is_empty()
            && let Ok(host) = self.volume.stat(path)
            && !self.notes.may_read(&host)
        {
            return Err(FsError::PermissionDenied);
        }
        Ok(())
    }

    fn host_metadata(&self, host: fs::Metadata) -> Result<Metadata> {
        let md = host.clone().try_into()?;
        Ok(self.notes.shown(&host, md))
    }
}

/// `(st_dev, st_ino)` of a host file. Other hosts have no stable pair in
/// the standard library, so their files give no key.
#[cfg(unix)]
fn host_lock_key(metadata: &fs::Metadata) -> Option<FileKey> {
    use std::os::unix::fs::MetadataExt;
    Some(FileKey::host(metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn host_lock_key(_metadata: &fs::Metadata) -> Option<FileKey> {
    None
}

/// A WASI timestamp, nanoseconds since the epoch, as the time of a host file.
fn file_time(nanos: u64) -> FileTime {
    FileTime::from_unix_time(
        (nanos / 1_000_000_000) as i64,
        (nanos % 1_000_000_000) as u32,
    )
}

impl crate::FileSystem for FileSystem {
    fn readlink(&self, path: &Path) -> Result<PathBuf> {
        let link = self.relative(path)?;
        let target = self.volume.read_link(&link)?;
        Ok(guest_target(self.volume.root(), &link, target))
    }

    /// The link is one of the host, so it is there after the program too. Only where no
    /// call of a guest can follow it out of the volume; elsewhere WASIX keeps it in memory.
    #[cfg(unix)]
    fn create_symlink(&self, source: &Path, target: &Path) -> Result<()> {
        if !self.volume.is_confined() {
            return Err(FsError::Unsupported);
        }
        self.volume.create_link(source, &self.relative(target)?)?;
        Ok(())
    }

    #[cfg(unix)]
    fn set_mode(&self, path: &Path, mode: u32) -> Result<()> {
        self.notes.set_mode(&self.open_to_change(path)?, mode)?;
        Ok(())
    }

    #[cfg(unix)]
    fn set_owner(&self, path: &Path, uid: u32, gid: u32) -> Result<()> {
        let host = self.volume.stat_itself(&self.relative(path)?)?;
        if !self.notes.set_owner(&host, uid, gid) {
            return Err(FsError::Unsupported);
        }
        Ok(())
    }

    /// The times of a link are [`FsError::Unsupported`]: opening it opens what it leads to.
    #[cfg(unix)]
    fn set_times(&self, path: &Path, atime: Option<u64>, mtime: Option<u64>) -> Result<()> {
        if self.volume.stat_itself(&self.relative(path)?)?.is_symlink() {
            return Err(FsError::Unsupported);
        }
        let file = self.open_to_change(path)?;
        filetime::set_file_handle_times(&file, atime.map(file_time), mtime.map(file_time))?;
        Ok(())
    }

    #[cfg(not(unix))]
    fn set_times(&self, path: &Path, atime: Option<u64>, mtime: Option<u64>) -> Result<()> {
        let path = self.relative(path)?;
        let old = self.volume.stat_itself(&path)?;
        // the volume is a path here
        let place = self.volume.root().unwrap_or(Path::new("/")).join(&path);
        filetime::set_symlink_file_times(
            &place,
            atime.map_or_else(|| FileTime::from_last_access_time(&old), file_time),
            mtime.map_or_else(|| FileTime::from_last_modification_time(&old), file_time),
        )?;
        Ok(())
    }

    #[cfg(unix)]
    fn create_dir_mode(&self, path: &Path, mode: u32) -> Result<()> {
        // The host's umask takes bits away; `set_mode` then gives it exactly `mode`.
        self.volume
            .create_folder(&self.relative(path)?, mode & 0o777 | OWNER_READS)?;
        self.set_mode(path, mode)
    }

    fn read_dir(&self, path: &Path) -> Result<ReadDir> {
        let path = self.relative(path)?;
        self.check_readable(&path)?;
        let folder = Path::new("/").join(&path);

        let mut data = Vec::new();
        for entry in self.volume.list(&path)? {
            let host = match self.volume.stat_itself(&path.join(&entry.name)) {
                Ok(host) => host,
                // removed since the folder was read
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            data.push(DirEntry {
                path: folder.join(entry.name),
                metadata: Ok(self.host_metadata(host)?),
            });
        }
        data.sort_by(|a, b| a.path.file_name().cmp(&b.path.file_name()));
        Ok(ReadDir::new(data))
    }

    fn check_list_dir(&self, path: &Path) -> Result<()> {
        let path = self.relative(path)?;
        self.check_readable(&path)?;
        // opens the folder, and that is what needs the permission
        #[cfg(unix)]
        self.open_folder(&path)?;
        #[cfg(not(unix))]
        self.volume.list(&path)?;
        Ok(())
    }

    fn list_dir(&self, path: &Path) -> Result<Vec<ListedEntry>> {
        let path = self.relative(path)?;
        self.check_readable(&path)?;
        Ok(self.volume.list(&path)?)
    }

    fn create_dir(&self, path: &Path) -> Result<()> {
        self.volume.create_folder(&self.relative(path)?, 0o777)?;
        Ok(())
    }

    fn remove_dir(&self, path: &Path) -> Result<()> {
        let path = self.below_root(path)?;
        let host = self.volume.stat_itself(&path)?;
        self.volume.remove_folder(&path)?;
        self.notes.forget_with_last_name(&host);
        Ok(())
    }

    fn rename<'a>(&'a self, from: &'a Path, to: &'a Path) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.volume
                .rename(&self.below_root(from)?, &self.below_root(to)?)?;
            Ok(())
        })
    }

    // Creates the link on disk. Without this method, WASIX only keeps the link
    // in memory, and it is lost when the program exits.
    fn hard_link(&self, source: &Path, target: &Path) -> Result<()> {
        self.volume
            .add_name(&self.relative(source)?, &self.relative(target)?)?;
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        let path = self.below_root(path)?;
        let host = self.volume.stat_itself(&path).ok();
        self.volume.remove_file(&path)?;
        if let Some(host) = host {
            self.notes.forget_with_last_name(&host);
        }
        Ok(())
    }

    fn new_open_options(&self) -> OpenOptions<'_> {
        OpenOptions::new(self)
    }

    fn lock_key_at(&self, path: &Path) -> Option<FileKey> {
        host_lock_key(&self.volume.stat(&self.relative(path).ok()?).ok()?)
    }

    fn metadata(&self, path: &Path) -> Result<Metadata> {
        self.host_metadata(self.volume.stat(&self.relative(path)?)?)
    }

    fn symlink_metadata(&self, path: &Path) -> Result<Metadata> {
        self.host_metadata(self.volume.stat_itself(&self.relative(path)?)?)
    }

    fn statfs(&self, path: &Path) -> Result<crate::FsStats> {
        Ok(self.volume.statfs(&self.relative(path)?)?)
    }

    fn sync_dir(&self, path: &Path) -> Result<()> {
        let path = self.relative(path)?;

        if !self.volume.stat(&path)?.is_dir() {
            return Err(FsError::BaseNotDirectory);
        }
        // A directory opened read-only flushes its entries with fsync on
        // Unix. Windows has no handle to flush a directory through.
        #[cfg(unix)]
        self.open_folder(&path)?.sync_all()?;
        Ok(())
    }
}

/// The entries of a folder, from the standard library. The type of an entry comes with its name on most systems, so only
/// the folder itself is asked.
pub(crate) fn listed_by_the_host(folder: &Path) -> io::Result<Vec<ListedEntry>> {
    #[cfg(unix)]
    let device = std::os::unix::fs::MetadataExt::dev(&fs::metadata(folder)?);

    fs::read_dir(folder)?
        .map(|entry| {
            let entry = entry?;
            Ok(ListedEntry {
                name: entry.file_name(),
                file_type: file_type_of(entry.file_type()?),
                #[cfg(unix)]
                file_id: Some(
                    FileKey::host(device, std::os::unix::fs::DirEntryExt::ino(&entry)).number(),
                ),
                #[cfg(not(unix))]
                file_id: None,
            })
        })
        .collect()
}

pub(crate) fn file_type_of(filetype: std::fs::FileType) -> FileType {
    let (char_device, block_device, socket, fifo) = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            (
                filetype.is_char_device(),
                filetype.is_block_device(),
                filetype.is_socket(),
                filetype.is_fifo(),
            )
        }
        #[cfg(not(unix))]
        {
            (false, false, false, false)
        }
    };

    FileType {
        dir: filetype.is_dir(),
        file: filetype.is_file(),
        symlink: filetype.is_symlink(),
        char_device,
        block_device,
        socket,
        fifo,
    }
}

/// The permission bits of a host file, or 0 where the host has none.
#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata) -> Option<u32> {
    None
}

/// The owner (uid, gid) of a host file, where the host has one.
#[cfg(unix)]
fn owner_of(meta: &std::fs::Metadata) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.uid(), meta.gid()))
}

#[cfg(not(unix))]
fn owner_of(_meta: &std::fs::Metadata) -> Option<(u32, u32)> {
    None
}

impl TryInto<Metadata> for std::fs::Metadata {
    type Error = io::Error;

    fn try_into(self) -> std::result::Result<Metadata, Self::Error> {
        Ok(Metadata {
            ft: file_type_of(self.file_type()),
            accessed: self
                .accessed()
                .and_then(|time| time.duration_since(UNIX_EPOCH).map_err(io::Error::other))
                .map_or(0, |time| time.as_nanos() as u64),
            created: self
                .created()
                .and_then(|time| time.duration_since(UNIX_EPOCH).map_err(io::Error::other))
                .map_or(0, |time| time.as_nanos() as u64),
            modified: self
                .modified()
                .and_then(|time| time.duration_since(UNIX_EPOCH).map_err(io::Error::other))
                .map_or(0, |time| time.as_nanos() as u64),
            len: self.len(),
            mode: mode_of(&self),
            owner: owner_of(&self).map(|(uid, gid)| Owner::Host { uid, gid }),
            file_id: host_lock_key(&self).map(|key| key.number()),
            #[cfg(unix)]
            links: Some(names_of(&self)),
            #[cfg(not(unix))]
            links: None,
        })
    }
}

impl crate::FileOpener for FileSystem {
    fn open(
        &self,
        path: &Path,
        conf: &OpenOptionsConfig,
    ) -> Result<Box<dyn VirtualFile + Send + Sync + 'static>> {
        let path = self.relative(path)?;
        // before the open, which can empty the file
        if conf.read() {
            self.check_readable(&path)?;
        }

        // TODO: handle create implying write, etc.
        let read = conf.read();
        let write = conf.write();

        // according to Rust's stdlib, specifying both truncate and append is nonsensical,
        // and it will return an error if we try to open a file with both flags set.
        // in order to prevent this, and stay compatible with native binaries, we just ignore
        // the append flag if truncate is set. the rationale behind this decision is that
        // truncate is going to be applied first and append is going to be ignored anyway.
        let append = if conf.truncate { false } else { conf.append() };

        let mut oo = fs::OpenOptions::new();
        oo.read(conf.read())
            .write(conf.write())
            .create_new(conf.create_new())
            .create(conf.create())
            .append(append)
            .truncate(conf.truncate());
        // A create mode applies only when this open surely creates the file
        // (create_new); with plain create an existing file keeps its mode.
        #[cfg(unix)]
        let create_mode = conf.mode.filter(|_| conf.create_new());
        #[cfg(unix)]
        if let Some(mode) = create_mode {
            use std::os::unix::fs::OpenOptionsExt;
            oo.mode(mode & 0o777);
        }
        #[cfg(unix)]
        let (flags, new_mode) = (
            open_flags(conf, append)?,
            create_mode.unwrap_or(0o666) & 0o777,
        );
        #[cfg(not(unix))]
        let (flags, new_mode) = (0, 0);
        let file = self.volume.open(&path, &oo, flags, new_mode)?;
        // The host's umask may have taken bits away; give it exactly `mode`.
        #[cfg(unix)]
        if let Some(mode) = create_mode {
            self.notes.set_mode(&file, mode)?;
        }
        let host_path = self.volume.root().unwrap_or(Path::new("")).join(&path);
        let mut file = File::new(self.handle.clone(), file, host_path, read, write, append);
        file.origin = Some(Origin {
            volume: self.volume.clone(),
            notes: self.notes.clone(),
            path,
        });
        Ok(Box::new(file))
    }
}

/// `conf` as the flags of `open(2)`, as the standard library has them.
#[cfg(unix)]
fn open_flags(conf: &OpenOptionsConfig, append: bool) -> Result<i32> {
    let access = match (conf.read(), conf.write(), append) {
        (true, false, false) => libc::O_RDONLY,
        (false, true, false) => libc::O_WRONLY,
        (true, true, false) => libc::O_RDWR,
        (false, _, true) => libc::O_WRONLY | libc::O_APPEND,
        (true, _, true) => libc::O_RDWR | libc::O_APPEND,
        (false, false, false) => return Err(FsError::InvalidInput),
    };
    let writes = conf.write() || append;
    if !writes && (conf.create() || conf.create_new() || conf.truncate()) {
        return Err(FsError::InvalidInput);
    }
    let made = match (conf.create(), conf.truncate(), conf.create_new()) {
        (_, _, true) => libc::O_CREAT | libc::O_EXCL,
        (true, true, false) => libc::O_CREAT | libc::O_TRUNC,
        (true, false, false) => libc::O_CREAT,
        (false, true, false) => libc::O_TRUNC,
        (false, false, false) => 0,
    };
    Ok(access | made)
}

/// Where a file was opened.
#[derive(Debug)]
struct Origin {
    volume: Arc<Volume>,
    notes: Arc<Notes>,
    /// Its path in the volume.
    path: PathBuf,
}

/// A thin wrapper around `std::fs::File`
#[derive(Debug)]
pub struct File {
    handle: Handle,
    /// For a file that is no regular one, a second descriptor of it, made at
    /// its first use: a server holds thousands of files open.
    inner: Option<tfs::File>,
    inner_std: fs::File,
    pub host_path: PathBuf,
    /// `None`: it was not opened through a [`FileSystem`].
    origin: Option<Origin>,
    /// Whether this is a regular file. It is asked at the first read, write or seek, so that a
    /// file which is only opened and closed does not pay for it. A regular file reads, writes and
    /// seeks on the calling thread. Every other kind of file (a FIFO, a character device, a
    /// socket) goes through `inner`, so a read that waits does not block the thread that polls it.
    regular: Option<bool>,
    /// The result of the last `start_seek` of a regular file, handed out by `poll_complete`.
    seek_result: Option<io::Result<u64>>,
    /// Whether the host has the file open with `O_APPEND`.
    appends: bool,
}

impl File {
    const READ: u16 = 1;
    const WRITE: u16 = 2;
    const APPEND: u16 = 4;

    /// creates a new host file from a `std::fs::File` and a path
    pub fn new(
        handle: Handle,
        file: fs::File,
        host_path: PathBuf,
        read: bool,
        write: bool,
        append: bool,
    ) -> Self {
        let mut _flags = 0;

        if read {
            _flags |= Self::READ;
        }

        if write {
            _flags |= Self::WRITE;
        }

        if append {
            _flags |= Self::APPEND;
        }

        Self {
            handle,
            inner_std: file,
            inner: None,
            host_path,
            origin: None,
            regular: None,
            seek_result: None,
            appends: append,
        }
    }

    /// Whether the file is a regular file. The answer is asked of the system once.
    fn is_regular(&mut self) -> bool {
        let file = &self.inner_std;
        *self
            .regular
            .get_or_insert_with(|| file.metadata().map(|m| m.is_file()).unwrap_or(false))
    }

    /// The file for the calls that may wait.
    fn waiting(&mut self) -> io::Result<Pin<&mut tfs::File>> {
        if self.inner.is_none() {
            self.inner = Some(tfs::File::from_std(self.inner_std.try_clone()?));
        }
        Ok(Pin::new(self.inner.as_mut().expect("made just now")))
    }

    fn metadata(&self) -> std::fs::Metadata {
        // FIXME: no unwrap!
        self.inner_std.metadata().unwrap()
    }
}

/// Whether the file system of `file` writes the dirty pages of a file back to its disk, and takes a
/// write through a shared mapping as a change of the file once a page was written back. A file system
/// in memory (tmpfs, ramfs) never writes its pages back, and the others are not known to do it.
#[cfg(target_os = "linux")]
fn writes_pages_back(file: &fs::File) -> bool {
    use std::os::unix::io::AsRawFd;

    const EXT4: u32 = 0xEF53;
    const XFS: u32 = 0x5846_5342;
    const BTRFS: u32 = 0x9123_683E;
    const F2FS: u32 = 0xF2F5_2010;

    // SAFETY: `statfs` is plain data, and the call only writes into it.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open for as long as `file` is borrowed.
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) } != 0 {
        return false;
    }
    matches!(stat.f_type as u32, EXT4 | XFS | BTRFS | F2FS)
}

#[async_trait::async_trait]
impl VirtualFile for File {
    fn last_accessed(&self) -> u64 {
        self.metadata()
            .accessed()
            .ok()
            .and_then(|ct| ct.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|ct| ct.as_nanos() as u64)
            .unwrap_or(0)
    }

    fn last_modified(&self) -> u64 {
        self.metadata()
            .modified()
            .ok()
            .and_then(|ct| ct.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|ct| ct.as_nanos() as u64)
            .unwrap_or(0)
    }

    fn created_time(&self) -> u64 {
        self.metadata()
            .created()
            .ok()
            .and_then(|ct| ct.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|ct| ct.as_nanos() as u64)
            .unwrap_or(0)
    }

    fn set_times(&mut self, atime: Option<u64>, mtime: Option<u64>) -> crate::Result<()> {
        filetime::set_file_handle_times(&self.inner_std, atime.map(file_time), mtime.map(file_time))
            .map_err(Into::into)
    }

    fn size(&self) -> u64 {
        self.metadata().len()
    }

    #[cfg(unix)]
    fn host_identity(&self) -> Option<crate::HostFileIdentity> {
        use std::os::unix::fs::MetadataExt;

        let meta = self.inner_std.metadata().ok()?;
        let nanos = |secs: i64, nsec: i64| i128::from(secs) * 1_000_000_000 + i128::from(nsec);
        Some(crate::HostFileIdentity {
            device: meta.dev(),
            inode: meta.ino(),
            len: meta.len(),
            modified_ns: nanos(meta.mtime(), meta.mtime_nsec()),
            changed_ns: nanos(meta.ctime(), meta.ctime_nsec()),
        })
    }

    #[cfg(target_os = "linux")]
    fn settle_host_file(&self) -> bool {
        writes_pages_back(&self.inner_std) && self.inner_std.sync_all().is_ok()
    }

    #[cfg(unix)]
    fn links(&self) -> Option<u64> {
        self.inner_std.metadata().ok().map(|meta| names_of(&meta))
    }

    fn set_len(&mut self, new_size: u64) -> crate::Result<()> {
        fs::File::set_len(&self.inner_std, new_size).map_err(Into::into)
    }

    #[cfg(unix)]
    fn set_mode(&mut self, mode: u32) -> crate::Result<()> {
        match &self.origin {
            Some(origin) => origin.notes.set_mode(&self.inner_std, mode),
            None => Notes::default().set_mode(&self.inner_std, mode),
        }
        .map_err(Into::into)
    }

    fn fs_stats(&self) -> crate::Result<crate::FsStats> {
        crate::host_statfs::host_fstatfs(&self.inner_std).map_err(Into::into)
    }

    #[cfg(unix)]
    fn set_append(&mut self, on: bool) -> bool {
        use std::os::unix::io::AsRawFd;

        if self.appends != on && self.is_regular() {
            let fd = self.inner_std.as_raw_fd();
            // SAFETY: the descriptor is open for as long as `inner_std` lives, and the calls only
            // read and set its status flags.
            let set = unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                let wanted = if on {
                    flags | libc::O_APPEND
                } else {
                    flags & !libc::O_APPEND
                };
                flags >= 0 && libc::fcntl(fd, libc::F_SETFL, wanted) == 0
            };
            if set {
                self.appends = on;
            }
        }
        self.appends && self.is_regular()
    }

    fn unlink(&mut self) -> Result<()> {
        match &self.origin {
            Some(origin) => origin.volume.remove_file(&origin.path),
            None => fs::remove_file(&self.host_path),
        }
        .map_err(Into::into)
    }

    fn get_special_fd(&self) -> Option<u32> {
        None
    }

    /// fstat of the open file, never of the path: a renamed or unlinked
    /// file that is still open keeps its key.
    fn lock_key(&self) -> Option<FileKey> {
        host_lock_key(&self.inner_std.metadata().ok()?)
    }

    fn sync(&mut self, data_only: bool) -> Result<()> {
        if !self.is_regular() {
            return Ok(());
        }
        Ok(if data_only {
            self.inner_std.sync_data()
        } else {
            self.inner_std.sync_all()
        }?)
    }

    #[cfg(unix)]
    fn host_file(&mut self) -> Result<Option<crate::HostFile>> {
        // What the descriptor was opened for, the kernel holds it to.
        Ok(Some(crate::HostFile {
            fd: self.inner_std.try_clone()?.into(),
            writable: true,
            may_shrink: true,
        }))
    }

    fn poll_read_ready(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        let cursor = match self.inner_std.stream_position() {
            Ok(a) => a,
            Err(err) => return Poll::Ready(Err(err)),
        };
        let end = match self.inner_std.seek(io::SeekFrom::End(0)) {
            Ok(a) => a,
            Err(err) => return Poll::Ready(Err(err)),
        };
        let _ = self.inner_std.seek(io::SeekFrom::Start(cursor));

        let remaining = end.saturating_sub(cursor);
        Poll::Ready(Ok(remaining as usize))
    }

    fn poll_write_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(8192))
    }
}

/// Runs `op` again while it is interrupted by a signal.
fn retry_interrupted<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match op() {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

impl AsyncRead for File {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.is_regular() {
            let dst = buf.initialize_unfilled();
            let read = retry_interrupted(|| (&self.inner_std).read(&mut *dst));
            return Poll::Ready(read.map(|n| buf.advance(n)));
        }
        let handle = self.handle.clone();
        let _guard = Handle::try_current().map_err(|_| handle.enter());
        self.waiting()?.poll_read(cx, buf)
    }
}

impl AsyncWrite for File {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.is_regular() {
            return Poll::Ready(retry_interrupted(|| (&self.inner_std).write(buf)));
        }
        let handle = self.handle.clone();
        let _guard = Handle::try_current().map_err(|_| handle.enter());
        self.waiting()?.poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let handle = self.handle.clone();
        let Some(inner) = self.inner.as_mut() else {
            // Nothing is buffered in this process: every write has reached the file.
            return Poll::Ready(Ok(()));
        };
        let _guard = Handle::try_current().map_err(|_| handle.enter());
        Pin::new(inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let handle = self.handle.clone();
        let Some(inner) = self.inner.as_mut() else {
            // Nothing is buffered in this process: every write has reached the file.
            return Poll::Ready(Ok(()));
        };
        let _guard = Handle::try_current().map_err(|_| handle.enter());
        Pin::new(inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        if self.is_regular() {
            return Poll::Ready(retry_interrupted(|| (&self.inner_std).write_vectored(bufs)));
        }
        let handle = self.handle.clone();
        let _guard = Handle::try_current().map_err(|_| handle.enter());
        self.waiting()?.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        true
    }
}

impl AsyncSeek for File {
    fn start_seek(mut self: Pin<&mut Self>, position: io::SeekFrom) -> io::Result<()> {
        if self.is_regular() {
            let result = (&self.inner_std).seek(position);
            self.seek_result = Some(result);
            return Ok(());
        }
        let handle = self.handle.clone();
        let _guard = Handle::try_current().map_err(|_| handle.enter());
        self.waiting()?.start_seek(position)
    }

    fn poll_complete(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        if let Some(result) = self.seek_result.take() {
            return Poll::Ready(result);
        }
        if self.regular == Some(true) {
            return Poll::Ready((&self.inner_std).stream_position());
        }
        let handle = self.handle.clone();
        let _guard = Handle::try_current().map_err(|_| handle.enter());
        self.waiting()?.poll_complete(cx)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        tracing::trace!(?self.host_path, "Closing host file");
    }
}

/// A wrapper type around Stdout that implements `VirtualFile`.
#[derive(Debug)]
pub struct Stdout {
    handle: Handle,
    inner: tokio::io::Stdout,
}
#[allow(dead_code)]
fn default_stdout() -> tokio::io::Stdout {
    tokio::io::stdout()
}
impl Default for Stdout {
    fn default() -> Self {
        Self {
            handle: Handle::current(),
            inner: tokio::io::stdout(),
        }
    }
}

/// Default size for write buffers.
///
/// Chosen to be both sufficiently large, and a multiple of the default page
/// size on most systems.
///
/// This value has limited meaning, since it is only used for buffer size hints,
/// and those hints are often ignored.
const DEFAULT_BUF_SIZE_HINT: usize = 8 * 1024;

#[async_trait::async_trait]
impl VirtualFile for Stdout {
    fn last_accessed(&self) -> u64 {
        0
    }

    fn last_modified(&self) -> u64 {
        0
    }

    fn created_time(&self) -> u64 {
        0
    }

    fn size(&self) -> u64 {
        0
    }

    fn set_len(&mut self, _new_size: u64) -> crate::Result<()> {
        Ok(())
    }

    fn unlink(&mut self) -> Result<()> {
        Ok(())
    }

    fn get_special_fd(&self) -> Option<u32> {
        Some(1)
    }

    fn poll_read_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(0))
    }

    fn poll_write_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(DEFAULT_BUF_SIZE_HINT))
    }
}

impl AsyncRead for Stdout {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::other("can not read from stdout")))
    }
}

impl AsyncWrite for Stdout {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

impl AsyncSeek for Stdout {
    fn start_seek(self: Pin<&mut Self>, _position: io::SeekFrom) -> io::Result<()> {
        Err(io::Error::other("can not seek stdout"))
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Err(io::Error::other("can not seek stdout")))
    }
}

/// A wrapper type around Stderr that implements `VirtualFile`.
#[derive(Debug)]
pub struct Stderr {
    handle: Handle,
    inner: tokio::io::Stderr,
}
#[allow(dead_code)]
fn default_stderr() -> tokio::io::Stderr {
    tokio::io::stderr()
}
impl Default for Stderr {
    fn default() -> Self {
        Self {
            handle: Handle::current(),
            inner: tokio::io::stderr(),
        }
    }
}

impl AsyncRead for Stderr {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::other("can not read from stderr")))
    }
}

impl AsyncWrite for Stderr {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

impl AsyncSeek for Stderr {
    fn start_seek(self: Pin<&mut Self>, _position: io::SeekFrom) -> io::Result<()> {
        Err(io::Error::other("can not seek stderr"))
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Err(io::Error::other("can not seek stderr")))
    }
}

#[async_trait::async_trait]
impl VirtualFile for Stderr {
    fn last_accessed(&self) -> u64 {
        0
    }

    fn last_modified(&self) -> u64 {
        0
    }

    fn created_time(&self) -> u64 {
        0
    }

    fn size(&self) -> u64 {
        0
    }

    fn set_len(&mut self, _new_size: u64) -> crate::Result<()> {
        Ok(())
    }

    fn unlink(&mut self) -> Result<()> {
        Ok(())
    }

    fn get_special_fd(&self) -> Option<u32> {
        Some(2)
    }

    fn poll_read_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(0))
    }

    fn poll_write_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(8192))
    }
}

/// A wrapper type around Stdin that implements `VirtualFile`.
#[derive(Debug)]
pub struct Stdin {
    read_buffer: Arc<std::sync::Mutex<Option<Bytes>>>,
    handle: Handle,
    inner: tokio::io::Stdin,
}
#[allow(dead_code)]
fn default_stdin() -> tokio::io::Stdin {
    tokio::io::stdin()
}
impl Default for Stdin {
    fn default() -> Self {
        Self {
            handle: Handle::current(),
            read_buffer: Arc::new(std::sync::Mutex::new(None)),
            inner: tokio::io::stdin(),
        }
    }
}

impl AsyncRead for Stdin {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let max_size = buf.remaining();
        if max_size == 0 {
            // tokio would start a read of no bytes, and the next read would take
            // its answer, 0 bytes, for the end of the input. An unbuffered `FILE`
            // of a C library reads with an empty second buffer each time.
            return Poll::Ready(Ok(()));
        }
        {
            let mut read_buffer = self.read_buffer.lock().unwrap();
            if let Some(read_buffer) = read_buffer.as_mut() {
                let buf_len = read_buffer.len();
                if buf_len > 0 {
                    let read = buf_len.min(max_size);
                    buf.put_slice(&read_buffer[..read]);
                    read_buffer.advance(read);
                    return Poll::Ready(Ok(()));
                }
            }
        }

        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);
        inner.poll_read(cx, buf)
    }
}

impl AsyncWrite for Stdin {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::other("can not wrote to stdin")))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::other("can not flush stdin")))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::Error::other("can not wrote to stdin")))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::other("can not wrote to stdin")))
    }
}

impl AsyncSeek for Stdin {
    fn start_seek(self: Pin<&mut Self>, _position: io::SeekFrom) -> io::Result<()> {
        Err(io::Error::other("can not seek stdin"))
    }

    fn poll_complete(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<u64>> {
        Poll::Ready(Err(io::Error::other("can not seek stdin")))
    }
}

#[async_trait::async_trait]
impl VirtualFile for Stdin {
    fn last_accessed(&self) -> u64 {
        0
    }
    fn last_modified(&self) -> u64 {
        0
    }
    fn created_time(&self) -> u64 {
        0
    }
    fn size(&self) -> u64 {
        0
    }
    fn set_len(&mut self, _new_size: u64) -> crate::Result<()> {
        Ok(())
    }
    fn unlink(&mut self) -> Result<()> {
        Ok(())
    }
    fn get_special_fd(&self) -> Option<u32> {
        Some(0)
    }
    fn poll_read_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        {
            let read_buffer = self.read_buffer.lock().unwrap();
            if let Some(read_buffer) = read_buffer.as_ref() {
                let buf_len = read_buffer.len();
                if buf_len > 0 {
                    return Poll::Ready(Ok(buf_len));
                }
            }
        }

        let _guard = Handle::try_current().map_err(|_| self.handle.enter());
        let inner = Pin::new(&mut self.inner);

        let mut buf = [0u8; 8192];
        let mut read_buf = ReadBuf::new(&mut buf[..]);
        match inner.poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {
                let buf = read_buf.filled();
                let buf_len = buf.len();

                let mut read_buffer = self.read_buffer.lock().unwrap();
                read_buffer.replace(Bytes::from(buf.to_vec()));
                Poll::Ready(Ok(buf_len))
            }
        }
    }
    fn poll_write_ready(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(0))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;
    use tokio::runtime::Handle;

    use super::FileSystem;
    use crate::FileSystem as FileSystemTrait;
    use crate::FsError;
    use crate::Owner;
    use std::path::Path;

    /// A read into an empty buffer takes nothing, and the next one goes on where the input is.
    #[cfg(unix)]
    #[test]
    fn an_empty_read_of_the_standard_input_does_not_end_it() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        use tokio::io::AsyncReadExt;

        const CHILD: &str = "VIRTUAL_FS_TEST_READS_STDIN";
        if std::env::var_os(CHILD).is_some() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let read = runtime.block_on(async {
                let mut stdin = super::Stdin::default();
                let mut read = Vec::new();
                loop {
                    let mut byte = [0u8; 1];
                    if stdin.read(&mut byte).await.unwrap() == 0 {
                        break read;
                    }
                    read.push(byte[0]);
                    // as `readv` does it after the first data: what is not there now is not waited for
                    let _ = futures::FutureExt::now_or_never(stdin.read(&mut []));
                }
            });
            assert_eq!(read, b"three bytes and more");
            return;
        }

        let name = "host_fs::tests::an_empty_read_of_the_standard_input_does_not_end_it";
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"three bytes and more").unwrap();
        drop(input);
        let output = child.wait_with_output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
    }

    /// Times are set on a folder, and a time that is not given stays. A link has none to set, and what it leads to keeps
    /// its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn set_times_reaches_a_folder_and_not_through_a_link() {
        const DAY: u64 = 86_400 * 1_000_000_000;
        let temp = TempDir::new().unwrap();
        std::fs::create_dir(temp.path().join("folder")).unwrap();
        std::os::unix::fs::symlink("folder", temp.path().join("link")).unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).unwrap();
        let folder = Path::new("/folder");
        fs.set_times(folder, Some(DAY), Some(2 * DAY)).unwrap();
        fs.set_times(folder, None, Some(3 * DAY + 1)).unwrap();
        assert_eq!(
            fs.set_times(Path::new("/link"), Some(9 * DAY), Some(9 * DAY)),
            Err(FsError::Unsupported)
        );
        let metadata = fs.metadata(folder).unwrap();
        assert_eq!(metadata.accessed, DAY);
        assert_eq!(metadata.modified, 3 * DAY + 1);
        assert_eq!(
            fs.set_times(Path::new("/missing"), None, Some(DAY)),
            Err(FsError::EntryNotFound)
        );
    }

    /// `list_dir` gives the names and types that `read_dir` gives, and a link is a link.
    #[tokio::test]
    async fn list_dir_gives_the_names_and_types_of_read_dir() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"a").unwrap();
        std::fs::write(temp.path().join("b.txt"), b"bb").unwrap();
        std::fs::create_dir(temp.path().join("bar")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", temp.path().join("link")).unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        let mut listed = fs.list_dir(Path::new("/")).unwrap();
        listed.sort_by(|a, b| a.name.cmp(&b.name));
        let read: Vec<crate::ListedEntry> = fs
            .read_dir(Path::new("/"))
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                crate::ListedEntry {
                    name: entry.file_name(),
                    file_type: entry.file_type().unwrap(),
                    file_id: entry.metadata.unwrap().file_id,
                }
            })
            .collect();
        assert_eq!(listed, read);
        assert!(
            listed
                .iter()
                .any(|e| e.name == "a.txt" && e.file_type.is_file())
        );
        assert!(
            listed
                .iter()
                .any(|e| e.name == "bar" && e.file_type.is_dir())
        );
        #[cfg(unix)]
        assert!(
            listed
                .iter()
                .any(|e| e.name == "link" && e.file_type.is_symlink() && !e.file_type.is_file())
        );

        assert_eq!(
            fs.list_dir(Path::new("/missing")).unwrap_err(),
            FsError::EntryNotFound
        );
        assert_eq!(
            fs.list_dir(Path::new("/a.txt")).unwrap_err(),
            fs.read_dir(Path::new("/a.txt")).unwrap_err()
        );
    }

    /// A folder that may not be read cannot be listed, also not through a mount; the tests of a
    /// user that may read everything skip that part.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_without_read_permission_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let closed = temp.path().join("closed");
        std::fs::create_dir(&closed).unwrap();
        let host = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let mounts = crate::MountFileSystem::new();
        mounts
            .mount(Path::new("/host"), std::sync::Arc::new(host.clone()))
            .unwrap();
        let mode = |mode| {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap()
        };

        // the ways a folder of the host gets under a package: a view of a part of it, and a stack
        let host: std::sync::Arc<dyn crate::FileSystem + Send + Sync> = std::sync::Arc::new(host);
        let part = crate::SubtreeFileSystem::new(host.clone(), "/closed");
        let stack =
            crate::OverlayFileSystem::new(crate::mem_fs::FileSystem::default(), [host.clone()]);

        mode(0o300);
        if std::fs::read_dir(&closed).is_err() {
            let denied = Err(FsError::PermissionDenied);
            assert_eq!(host.check_list_dir(Path::new("/closed")), denied);
            assert_eq!(mounts.check_list_dir(Path::new("/host/closed")), denied);
            assert_eq!(part.check_list_dir(Path::new("/")), denied);
            assert_eq!(stack.check_list_dir(Path::new("/closed")), denied);
        }
        assert_eq!(mounts.check_list_dir(Path::new("/host")), Ok(()));
        assert_eq!(mounts.check_list_dir(Path::new("/")), Ok(()));
        assert_eq!(stack.check_list_dir(Path::new("/")), Ok(()));
        mode(0o700);
        assert_eq!(stack.check_list_dir(Path::new("/closed")), Ok(()));
        assert_eq!(mounts.check_list_dir(Path::new("/host/closed")), Ok(()));
    }

    #[tokio::test]
    async fn set_times_reads_nanoseconds() {
        use crate::VirtualFile;
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("t.txt"), b"x").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let mut file = fs
            .new_open_options()
            .write(true)
            .open(Path::new("/t.txt"))
            .unwrap();
        // one day and 5 ns after the epoch, as a WASI timestamp
        let t = 86_400 * 1_000_000_000 + 5;
        file.set_times(Some(t), Some(t)).unwrap();
        let modified = std::fs::metadata(temp.path().join("t.txt"))
            .unwrap()
            .modified()
            .unwrap();
        let since = modified.duration_since(std::time::UNIX_EPOCH).unwrap();
        assert_eq!(since.as_secs(), 86_400);
    }

    #[tokio::test]
    async fn test_new_filesystem() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("foo2.txt"), b"").unwrap();

        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        assert!(
            fs.read_dir(Path::new("/")).is_ok(),
            "NativeFS can read root"
        );
        assert!(
            fs.new_open_options()
                .read(true)
                .open(Path::new("/foo2.txt"))
                .is_ok(),
            "created foo2.txt"
        );
    }

    /// Two opens of one file that append in turn: each write goes to the end as it is then.
    #[cfg(unix)]
    #[tokio::test]
    async fn appends_from_two_opens() {
        use tokio::io::{AsyncSeekExt, AsyncWriteExt};

        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).unwrap();
        let open = || {
            fs.new_open_options()
                .write(true)
                .create(true)
                .open(Path::new("log"))
                .unwrap()
        };
        let (mut one, mut two) = (open(), open());
        assert!(one.set_append(true) && two.set_append(true));
        for _ in 0..2 {
            one.write_all(b"one ").await.unwrap();
            two.write_all(b"two ").await.unwrap();
        }
        assert_eq!(two.stream_position().await.unwrap(), 16);

        // Without it a write goes to where the file stands.
        assert!(!two.set_append(false));
        two.seek(std::io::SeekFrom::Start(0)).await.unwrap();
        two.write_all(b"TWO").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(temp.path().join("log")).unwrap(),
            "TWO two one two "
        );
    }

    #[tokio::test]
    async fn test_create_dir() {
        let temp: TempDir = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        assert_eq!(
            fs.create_dir(Path::new("../")),
            Err(FsError::AlreadyExists),
            "creating a directory out of bounds",
        );

        assert_eq!(
            fs.create_dir(Path::new("/foo")),
            Ok(()),
            "creating a directory",
        );

        assert!(
            temp.path().join("foo").exists(),
            "foo dir exists in host_fs"
        );

        let cur_dir = read_dir_names(&fs, "/");

        if !cur_dir.contains(&"foo".to_string()) {
            panic!("cur_dir does not contain foo: {cur_dir:#?}");
        }

        assert!(
            cur_dir.contains(&"foo".to_string()),
            "the root is updated and well-defined"
        );

        assert_eq!(
            fs.create_dir(Path::new("foo/bar")),
            Ok(()),
            "creating a sub-directory",
        );

        assert!(
            temp.path().join("foo").join("bar").exists(),
            "foo dir exists in host_fs"
        );

        let foo_dir = read_dir_names(&fs, Path::new("/foo"));

        assert!(
            foo_dir.contains(&"bar".to_string()),
            "the foo directory is updated and well-defined"
        );

        let bar_dir = read_dir_names(&fs, Path::new("/foo/bar"));

        assert!(
            bar_dir.is_empty(),
            "the foo directory is updated and well-defined"
        );
    }

    #[tokio::test]
    async fn test_remove_dir() {
        let temp: TempDir = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        assert_eq!(
            fs.remove_dir(Path::new("/foo")),
            Err(FsError::EntryNotFound),
            "cannot remove a directory that doesn't exist",
        );

        assert_eq!(
            fs.create_dir(Path::new("foo")),
            Ok(()),
            "creating a directory",
        );

        assert_eq!(
            fs.create_dir(Path::new("foo/bar")),
            Ok(()),
            "creating a sub-directory",
        );

        assert!(temp.path().join("foo/bar").exists(), "./foo/bar exists");

        assert_eq!(
            fs.remove_dir(Path::new("foo")),
            Err(FsError::DirectoryNotEmpty),
            "removing a directory that has children",
        );

        assert_eq!(
            fs.remove_dir(Path::new("foo/bar")),
            Ok(()),
            "removing a sub-directory",
        );

        assert_eq!(
            fs.remove_dir(Path::new("foo")),
            Ok(()),
            "removing a directory",
        );

        let cur_dir = read_dir_names(&fs, "/");

        assert!(
            !cur_dir.contains(&"foo".to_string()),
            "the foo directory still exists"
        );
    }

    fn read_dir_names(fs: &FileSystem, path: impl AsRef<Path>) -> Vec<String> {
        fs.read_dir(path.as_ref())
            .unwrap()
            .filter_map(|entry| Some(entry.ok()?.file_name().to_str()?.to_string()))
            .collect::<Vec<_>>()
    }

    #[tokio::test]
    async fn test_rename() {
        let temp: TempDir = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        std::fs::create_dir_all(temp.path().join("foo").join("qux")).unwrap();
        let foo = Path::new("foo");
        let bar = Path::new("bar");
        let foo_realpath = temp.path().join(foo);
        let bar_realpath = temp.path().join(bar);

        assert_eq!(
            fs.rename(Path::new("/"), Path::new("/bar")).await,
            Err(FsError::BaseNotDirectory),
            "renaming a directory that has no parent",
        );
        assert_eq!(
            fs.rename(Path::new("/foo"), Path::new("/")).await,
            Err(FsError::BaseNotDirectory),
            "renaming to a directory that has no parent",
        );

        assert_eq!(
            fs.rename(foo, &foo.join("bar").join("baz"),).await,
            Err(FsError::EntryNotFound),
            "renaming to a directory that has parent that doesn't exist",
        );

        // On Windows, rename "to" must not be an existing directory
        #[cfg(not(target_os = "windows"))]
        assert_eq!(fs.create_dir(bar), Ok(()));

        assert_eq!(
            fs.rename(foo, bar).await,
            Ok(()),
            "renaming to a directory that has parent that exists",
        );

        assert!(
            fs.new_open_options()
                .write(true)
                .create_new(true)
                .open(bar.join("hello1.txt"))
                .is_ok(),
            "creating a new file (`hello1.txt`)",
        );
        assert!(
            fs.new_open_options()
                .write(true)
                .create_new(true)
                .open(bar.join("hello2.txt"))
                .is_ok(),
            "creating a new file (`hello2.txt`)",
        );

        let cur_dir = read_dir_names(&fs, Path::new("/"));

        assert!(
            !cur_dir.contains(&"foo".to_string()),
            "the foo directory still exists"
        );

        assert!(
            cur_dir.contains(&"bar".to_string()),
            "the bar directory still exists"
        );

        let bar_dir = read_dir_names(&fs, bar);

        if !bar_dir.contains(&"qux".to_string()) {
            println!("qux does not exist: {bar_dir:?}")
        }

        let qux_dir = read_dir_names(&fs, bar.join("qux"));

        assert!(qux_dir.is_empty(), "the qux directory is empty");

        assert!(
            bar_realpath.join("hello1.txt").exists(),
            "the /bar/hello1.txt file exists"
        );

        assert!(
            bar_realpath.join("hello2.txt").exists(),
            "the /bar/hello2.txt file exists"
        );

        assert_eq!(fs.create_dir(foo), Ok(()), "create ./foo again");

        assert_eq!(
            fs.rename(&bar.join("hello2.txt"), &foo.join("world2.txt"))
                .await,
            Ok(()),
            "renaming (and moving) a file",
        );

        assert_eq!(
            fs.rename(foo, &bar.join("baz")).await,
            Ok(()),
            "renaming a directory",
        );

        assert_eq!(
            fs.rename(&bar.join("hello1.txt"), &bar.join("world1.txt"))
                .await,
            Ok(()),
            "renaming a file (in the same directory)",
        );

        assert!(bar_realpath.exists(), "./bar exists");
        assert!(bar_realpath.join("baz").exists(), "./bar/baz exists");
        assert!(!foo_realpath.exists(), "foo does not exist anymore");
        assert!(
            bar_realpath.join("baz/world2.txt").exists(),
            "/bar/baz/world2.txt exists"
        );
        assert!(
            bar_realpath.join("world1.txt").exists(),
            "/bar/world1.txt (ex hello1.txt) exists"
        );
        assert!(
            !bar_realpath.join("hello1.txt").exists(),
            "hello1.txt was moved"
        );
        assert!(
            !bar_realpath.join("hello2.txt").exists(),
            "hello2.txt was moved"
        );
        assert!(
            bar_realpath.join("baz/world2.txt").exists(),
            "world2.txt was moved to the correct place"
        );
    }

    #[tokio::test]
    async fn test_rename_across_directories_preserves_hard_links() {
        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).unwrap();
        let from = temp.path().join("from");
        let to = temp.path().join("dir/to");
        std::fs::create_dir(temp.path().join("dir")).unwrap();
        std::fs::write(&from, b"new").unwrap();
        std::fs::write(&to, b"old").unwrap();
        std::fs::hard_link(&from, temp.path().join("source_alias")).unwrap();
        std::fs::hard_link(&to, temp.path().join("destination_alias")).unwrap();

        fs.rename(Path::new("from"), Path::new("dir/to"))
            .await
            .unwrap();

        assert!(!from.exists());
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert_eq!(
            std::fs::read(temp.path().join("destination_alias")).unwrap(),
            b"old",
        );
        std::fs::write(&to, b"updated").unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("source_alias")).unwrap(),
            b"updated",
        );
    }

    /// The metadata of a host file carries its permission bits.
    #[cfg(unix)]
    #[tokio::test]
    async fn metadata_carries_the_host_permission_bits() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        let host = temp.path().join("tool");
        std::fs::write(&host, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert_eq!(fs.metadata(Path::new("/tool")).unwrap().mode, Some(0o750));

        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(fs.metadata(Path::new("/tool")).unwrap().mode, Some(0o640));

        // A directory takes a chmod by path.
        std::fs::create_dir(temp.path().join("dir")).unwrap();
        fs.set_mode(Path::new("/dir"), 0o700).unwrap();
        assert_eq!(fs.metadata(Path::new("/dir")).unwrap().mode, Some(0o700));

        // And its owner: this process made it.
        use std::os::unix::fs::MetadataExt;
        let own = std::fs::metadata(&host).unwrap();
        let md = fs.metadata(Path::new("/tool")).unwrap();
        assert_eq!(
            md.owner,
            Some(Owner::Host {
                uid: own.uid(),
                gid: own.gid()
            })
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_recorded_owner_follows_the_file_and_goes_with_its_last_link() {
        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        std::fs::write(temp.path().join("made"), b"x").unwrap();

        fs.set_owner(Path::new("/made"), 0, 0).unwrap();
        let guest = Some(Owner::Guest { uid: 0, gid: 0 });
        assert_eq!(fs.metadata(Path::new("/made")).unwrap().owner, guest);

        // A rename and a hard link keep it; read_dir shows it too.
        fs.rename(Path::new("/made"), Path::new("/moved"))
            .await
            .unwrap();
        fs.hard_link(Path::new("/moved"), Path::new("/link"))
            .unwrap();
        assert_eq!(fs.metadata(Path::new("/link")).unwrap().owner, guest);
        let listed = fs.read_dir(Path::new("/")).unwrap();
        let owners: Vec<_> = listed.map(|e| e.unwrap().metadata.unwrap().owner).collect();
        assert_eq!(owners, vec![guest, guest]);

        // Removing one link keeps it for the other; removing the last forgets it.
        fs.remove_file(Path::new("/moved")).unwrap();
        assert_eq!(fs.metadata(Path::new("/link")).unwrap().owner, guest);
        fs.remove_file(Path::new("/link")).unwrap();
        assert!(fs.notes.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_create_mode_is_exact_and_only_for_a_new_file() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        // 0o666 would lose bits to a 022 umask; the engine gives it exactly.
        let mut conf = fs.new_open_options().get_config();
        conf.write = true;
        conf.create_new = true;
        conf.mode = Some(0o666);
        drop(crate::FileOpener::open(&fs, Path::new("/new"), &conf).unwrap());
        assert_eq!(fs.metadata(Path::new("/new")).unwrap().mode, Some(0o666));

        // An existing file keeps its mode under plain create.
        std::fs::set_permissions(
            temp.path().join("new"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        conf.create_new = false;
        conf.create = true;
        conf.mode = Some(0o644);
        drop(crate::FileOpener::open(&fs, Path::new("/new"), &conf).unwrap());
        assert_eq!(fs.metadata(Path::new("/new")).unwrap().mode, Some(0o600));

        // A directory, with the sticky bit.
        fs.create_dir_mode(Path::new("/shared"), 0o1777).unwrap();
        assert_eq!(
            fs.metadata(Path::new("/shared")).unwrap().mode,
            Some(0o1777)
        );
    }

    #[tokio::test]
    async fn test_metadata() {
        use std::thread::sleep;
        use std::time::Duration;

        let temp = TempDir::new().unwrap();

        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        let root_metadata = fs.metadata(Path::new("/")).unwrap();

        assert!(root_metadata.ft.dir);
        // it seems created is not available on musl, at least on CI testing.
        #[cfg(not(target_env = "musl"))]
        assert_eq!(root_metadata.accessed, root_metadata.created);
        #[cfg(not(target_env = "musl"))]
        assert_eq!(root_metadata.modified, root_metadata.created);
        assert!(root_metadata.modified > 0);

        let foo = Path::new("foo");

        assert_eq!(fs.create_dir(foo), Ok(()));

        let foo_metadata = fs.metadata(foo);
        assert!(foo_metadata.is_ok());
        let foo_metadata = foo_metadata.unwrap();

        assert!(foo_metadata.ft.dir);
        #[cfg(not(target_env = "musl"))]
        assert_eq!(foo_metadata.accessed, foo_metadata.created);
        #[cfg(not(target_env = "musl"))]
        assert_eq!(foo_metadata.modified, foo_metadata.created);
        assert!(foo_metadata.modified > 0);

        sleep(Duration::from_secs(3));

        let bar = Path::new("bar");

        assert_eq!(fs.rename(foo, bar).await, Ok(()));

        let bar_metadata = fs.metadata(bar).unwrap();
        assert!(bar_metadata.ft.dir);
        assert!(bar_metadata.accessed >= foo_metadata.accessed);
        assert_eq!(bar_metadata.created, foo_metadata.created);
        // as on Linux: a new name is no change of the file
        assert_eq!(bar_metadata.modified, foo_metadata.modified);

        let root_metadata = fs.metadata(Path::new("/")).unwrap();
        assert!(
            root_metadata.modified > foo_metadata.modified,
            "the parent modified time was updated"
        );
    }

    #[tokio::test]
    async fn test_rejects_host_absolute_paths_inside_root() {
        let temp = TempDir::new().unwrap();
        // Some platforms (e.g. mac) symlink /tmp to /private/tmp, so we need to canonicalize
        // the path to get the real one, making sure the guest and host paths line up.
        let temp_canon = super::canonicalize(temp.path()).expect("canonicalize temp dir");

        let file_path = temp_canon.join("foo.txt");
        std::fs::write(&file_path, b"hello").unwrap();

        let fs = FileSystem::new(Handle::current(), &temp_canon).expect("get filesystem");

        assert_eq!(fs.metadata(&file_path), Err(FsError::InvalidInput));
        assert!(matches!(
            fs.new_open_options().read(true).open(&file_path),
            Err(FsError::InvalidInput)
        ));
    }

    #[tokio::test]
    async fn test_remove_file() {
        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        assert!(
            fs.new_open_options()
                .write(true)
                .create_new(true)
                .open(Path::new("foo.txt"))
                .is_ok(),
            "creating a new file",
        );

        assert!(read_dir_names(&fs, Path::new("/")).contains(&"foo.txt".to_string()));

        assert!(temp.path().join("foo.txt").is_file());

        assert_eq!(
            fs.remove_file(Path::new("foo.txt")),
            Ok(()),
            "removing a file that exists",
        );

        assert!(!temp.path().join("foo.txt").exists());

        assert_eq!(
            fs.remove_file(Path::new("foo.txt")),
            Err(FsError::EntryNotFound),
            "removing a file that doesn't exists",
        );
    }

    #[tokio::test]
    async fn test_readdir() {
        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        assert_eq!(fs.create_dir(Path::new("foo")), Ok(()), "creating `foo`");
        assert_eq!(
            fs.create_dir(Path::new("foo/sub")),
            Ok(()),
            "creating `sub`"
        );
        assert_eq!(fs.create_dir(Path::new("bar")), Ok(()), "creating `bar`");
        assert_eq!(fs.create_dir(Path::new("baz")), Ok(()), "creating `bar`");
        assert!(
            fs.new_open_options()
                .write(true)
                .create_new(true)
                .open(Path::new("a.txt"))
                .is_ok(),
            "creating `a.txt`",
        );
        assert!(
            fs.new_open_options()
                .write(true)
                .create_new(true)
                .open(Path::new("b.txt"))
                .is_ok(),
            "creating `b.txt`",
        );

        let readdir = fs.read_dir(Path::new("/"));

        assert!(
            readdir.is_ok(),
            "reading the directory `{}`",
            Path::new("/").display()
        );

        let mut readdir = readdir.unwrap();

        let next = readdir.next().unwrap().unwrap();
        assert!(next.path.ends_with("a.txt"), "checking entry #1");
        assert!(next.metadata().unwrap().is_file(), "checking entry #1");

        let next = readdir.next().unwrap().unwrap();
        assert!(next.path.ends_with("b.txt"), "checking entry #2");
        assert!(next.metadata().unwrap().is_file(), "checking entry #2");

        let next = readdir.next().unwrap().unwrap();
        assert!(next.path.ends_with("bar"), "checking entry #3");
        assert!(next.metadata().unwrap().is_dir(), "checking entry #3");

        let next = readdir.next().unwrap().unwrap();
        assert!(next.path.ends_with("baz"), "checking entry #4");
        assert!(next.metadata().unwrap().is_dir(), "checking entry #4");

        let next = readdir.next().unwrap().unwrap();
        assert!(next.path.ends_with("foo"), "checking entry #5");
        assert!(next.metadata().unwrap().is_dir(), "checking entry #5");

        if let Some(s) = readdir.next() {
            panic!("next: {s:?}");
        }
    }

    /// The identity of `/name` as the file system `fs` opens it.
    #[cfg(unix)]
    fn identity_of(fs: &FileSystem, name: &str) -> crate::HostFileIdentity {
        fs.new_open_options()
            .read(true)
            .open(Path::new(name))
            .unwrap()
            .host_identity()
            .expect("a host file has an identity")
    }

    /// Long enough for the clock of any file system to tick.
    #[cfg(unix)]
    fn tick() {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_host_identity_of_an_unchanged_file() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"aaaa").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        let first = identity_of(&fs, "/a.txt");
        tick();
        assert_eq!(first, identity_of(&fs, "/a.txt"));
        assert_eq!(first.len, 4);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_host_identity_of_a_file_written_in_place_with_the_time_put_back() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("a.txt");
        std::fs::write(&path, b"aaaa").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let before = identity_of(&fs, "/a.txt");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();

        tick();
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        std::io::Write::write_all(&mut &file, b"bbbb").unwrap();
        file.set_modified(modified).unwrap();
        let after = identity_of(&fs, "/a.txt");

        assert_eq!(before.inode, after.inode);
        assert_eq!(before.len, after.len);
        assert_eq!(before.modified_ns, after.modified_ns, "the time is back");
        assert!(after.changed_ns > before.changed_ns);
        assert_ne!(before, after);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_host_identity_of_a_file_written_in_place_with_a_new_time() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("a.txt");
        std::fs::write(&path, b"aaaa").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let before = identity_of(&fs, "/a.txt");

        tick();
        std::fs::write(&path, b"bbbb").unwrap();
        let after = identity_of(&fs, "/a.txt");

        assert_eq!(before.inode, after.inode);
        assert!(after.modified_ns > before.modified_ns);
        assert_ne!(before, after);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_host_identity_of_a_file_renamed_over() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"aaaa").unwrap();
        std::fs::write(temp.path().join("b.txt"), b"bbbb").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let before = identity_of(&fs, "/a.txt");

        std::fs::rename(temp.path().join("b.txt"), temp.path().join("a.txt")).unwrap();
        let after = identity_of(&fs, "/a.txt");

        assert_ne!(before.inode, after.inode);
        assert_ne!(before, after);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_host_identity_of_a_file_removed_and_created_again() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("a.txt");
        std::fs::write(&path, b"aaaa").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let before = identity_of(&fs, "/a.txt");

        tick();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"aaaa").unwrap();
        let after = identity_of(&fs, "/a.txt");

        // The inode number may be reused. The times are not.
        assert_ne!(before, after);
    }

    #[tokio::test]
    async fn test_host_identity_of_a_file_that_is_not_a_host_file() {
        let fs = crate::mem_fs::FileSystem::default();
        let file = fs
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/a.txt"))
            .unwrap();

        assert_eq!(file.host_identity(), None);
    }

    /// A shared writable mapping of the file at a path, created here with two zeroed pages.
    #[cfg(target_os = "linux")]
    struct Mapped {
        _file: std::fs::File,
        base: *mut u8,
    }

    #[cfg(target_os = "linux")]
    impl Mapped {
        const LEN: usize = 8192;

        fn new(path: &Path) -> Self {
            use std::os::unix::io::AsRawFd;

            std::fs::write(path, vec![0u8; Self::LEN]).unwrap();
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap();
            // SAFETY: a fresh shared mapping of a file that this test owns.
            let base = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    Self::LEN,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            assert_ne!(base, libc::MAP_FAILED);
            Mapped {
                _file: file,
                base: base as *mut u8,
            }
        }

        fn write(&self, value: u8) {
            // SAFETY: the mapping is `LEN` bytes long and lives as long as `self`.
            unsafe { self.base.write_volatile(value) };
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for Mapped {
        fn drop(&mut self) {
            // SAFETY: the mapping of `new`, not used after this.
            unsafe { libc::munmap(self.base as *mut libc::c_void, Self::LEN) };
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_a_write_through_a_mapping_moves_the_identity_once_the_file_is_settled() {
        // The temporary folder of a machine can be a memory file system, which writes nothing back.
        // The source folder is on a disk.
        let temp = TempDir::new_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let map = Mapped::new(&temp.path().join("a.bin"));
        let open = || {
            fs.new_open_options()
                .read(true)
                .open(Path::new("/a.bin"))
                .unwrap()
        };

        // The first write faults and sets the time. The page is dirty from then on.
        tick();
        map.write(1);

        // Without the barrier, a second write to the dirty page can change the bytes and leave
        // the identity as it was. The kernel decides, so this is printed and not asserted.
        tick();
        let file = open();
        let unsettled = file.host_identity().unwrap();
        map.write(2);
        eprintln!(
            "settle_host_file: without the barrier the identity changed after a write to a dirty page: {}",
            unsettled != file.host_identity().unwrap()
        );

        tick();
        if !file.settle_host_file() {
            eprintln!("settle_host_file: the source folder is on a file system without write back");
            return;
        }
        let before = file.host_identity().unwrap();
        tick();
        map.write(3);
        let after = file.host_identity().unwrap();

        assert_eq!(before.inode, after.inode);
        assert_eq!(before.len, after.len);
        assert_ne!(before, after, "a write after the barrier has to fault");
        assert_eq!(std::fs::read(temp.path().join("a.bin")).unwrap()[0], 3);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_a_file_in_memory_is_not_settled() {
        const TMPFS: u32 = 0x0102_1994;
        let shm = Path::new("/dev/shm");
        let Ok(temp) = TempDir::new_in(shm) else {
            return;
        };
        // SAFETY: `statfs` is plain data, and the call only writes into it.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        let cpath = std::ffi::CString::new(temp.path().to_str().unwrap()).unwrap();
        // SAFETY: a valid, terminated path and a valid pointer.
        if unsafe { libc::statfs(cpath.as_ptr(), &mut stat) } != 0 || stat.f_type as u32 != TMPFS {
            return;
        }
        std::fs::write(temp.path().join("a.bin"), b"aaaa").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let file = fs
            .new_open_options()
            .read(true)
            .open(Path::new("/a.bin"))
            .unwrap();

        assert!(!file.settle_host_file());
    }

    #[tokio::test]
    async fn test_a_file_that_is_not_a_host_file_is_not_settled() {
        let fs = crate::mem_fs::FileSystem::default();
        let file = fs
            .new_open_options()
            .create(true)
            .write(true)
            .open(Path::new("/a.txt"))
            .unwrap();

        assert!(!file.settle_host_file());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_hard_link_creates_a_second_name_on_disk() {
        use std::os::unix::fs::MetadataExt;

        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"aaaa").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        fs.hard_link(Path::new("/a.txt"), Path::new("/b.txt"))
            .unwrap();

        let first = std::fs::metadata(temp.path().join("a.txt")).unwrap();
        let second = std::fs::metadata(temp.path().join("b.txt")).unwrap();
        assert_eq!(first.ino(), second.ino());
        assert_eq!(first.nlink(), 2);
        assert_eq!(std::fs::read(temp.path().join("b.txt")).unwrap(), b"aaaa");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_remove_file_removes_one_name_of_a_hard_link() {
        let temp = TempDir::new().unwrap();
        std::fs::write(temp.path().join("a.txt"), b"aaaa").unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        fs.hard_link(Path::new("/a.txt"), Path::new("/b.txt"))
            .unwrap();

        fs.remove_file(Path::new("/b.txt")).unwrap();

        assert!(!temp.path().join("b.txt").exists());
        assert_eq!(std::fs::read(temp.path().join("a.txt")).unwrap(), b"aaaa");
    }

    #[tokio::test]
    async fn test_hard_link_to_a_missing_file_fails() {
        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");

        assert_eq!(
            fs.hard_link(Path::new("/missing.txt"), Path::new("/b.txt")),
            Err(FsError::EntryNotFound)
        );
        assert!(!temp.path().join("b.txt").exists());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn regular_file_reads_writes_and_seeks_on_the_calling_thread() {
        use std::io::SeekFrom;
        use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let mut file = fs
            .new_open_options()
            .read(true)
            .write(true)
            .create(true)
            .open(Path::new("/data.bin"))
            .unwrap();

        file.write_all(b"hello world").await.unwrap();
        file.flush().await.unwrap();
        assert_eq!(
            std::fs::read(temp.path().join("data.bin")).unwrap(),
            b"hello world"
        );

        assert_eq!(file.seek(SeekFrom::Start(6)).await.unwrap(), 6);
        let mut word = [0u8; 5];
        file.read_exact(&mut word).await.unwrap();
        assert_eq!(&word, b"world");

        assert_eq!(file.seek(SeekFrom::End(0)).await.unwrap(), 11);
        assert_eq!(file.seek(SeekFrom::Current(0)).await.unwrap(), 11);
        // A vectored write may take fewer bytes than the slices hold (on Windows it writes
        // the first non-empty slice only), so write until nothing is left.
        let mut parts = [
            std::io::IoSlice::new(b", "),
            std::io::IoSlice::new(b"again"),
        ];
        let mut remaining: &mut [std::io::IoSlice<'_>] = &mut parts;
        let mut written = 0;
        while !remaining.is_empty() {
            let n = file.write_vectored(remaining).await.unwrap();
            assert!(n > 0, "a vectored write of data makes progress");
            written += n;
            std::io::IoSlice::advance_slices(&mut remaining, n);
        }
        file.flush().await.unwrap();
        assert_eq!(written, 7);

        file.seek(SeekFrom::Start(0)).await.unwrap();
        let mut all = Vec::new();
        file.read_to_end(&mut all).await.unwrap();
        assert_eq!(all, b"hello world, again");
        assert_eq!(
            std::fs::read(temp.path().join("data.bin")).unwrap(),
            b"hello world, again",
            "the file on disk is what was written, nothing is held back"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn regular_file_large_write_and_read() {
        use std::io::SeekFrom;
        use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

        let temp = TempDir::new().unwrap();
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        let mut file = fs
            .new_open_options()
            .read(true)
            .write(true)
            .create(true)
            .open(Path::new("/big.bin"))
            .unwrap();
        let data: Vec<u8> = (0..3 * 1024 * 1024 + 17).map(|i| (i % 251) as u8).collect();
        file.write_all(&data).await.unwrap();
        file.flush().await.unwrap();
        file.seek(SeekFrom::Start(0)).await.unwrap();
        let mut back = vec![0u8; data.len()];
        file.read_exact(&mut back).await.unwrap();
        assert!(back == data, "3 MiB read back is not what was written");
        assert_eq!(
            file.read(&mut [0u8; 8]).await.unwrap(),
            0,
            "end of the file reads zero bytes"
        );
    }

    /// A read that waits (a FIFO with a late writer) must not block the thread that polls it:
    /// on a runtime of one thread another task keeps running while the read waits.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn slow_read_of_a_fifo_does_not_block_the_executor() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let temp = TempDir::new().unwrap();
        let fifo = temp.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if !matches!(made, Ok(status) if status.success()) {
            eprintln!("mkfifo is not available: the test is skipped");
            return;
        }
        let fs = FileSystem::new(Handle::current(), temp.path()).expect("get filesystem");
        // Read and write: opening a FIFO that way does not wait for the other end.
        let mut file = fs
            .new_open_options()
            .read(true)
            .write(true)
            .open(Path::new("/pipe"))
            .unwrap();

        let ticks = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                counter.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });
        let writer = std::thread::spawn({
            let fifo = fifo.clone();
            move || {
                std::thread::sleep(std::time::Duration::from_millis(300));
                std::fs::write(&fifo, b"late").unwrap();
            }
        });

        let mut buf = [0u8; 4];
        file.read_exact(&mut buf).await.unwrap();
        writer.join().unwrap();
        ticker.abort();
        assert_eq!(&buf, b"late");
        assert!(
            ticks.load(Ordering::Relaxed) > 100,
            "the executor did not run another task while the read waited: {} ticks",
            ticks.load(Ordering::Relaxed)
        );
    }
}
